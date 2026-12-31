
use crate::Fact;
use std::collections::BTreeMap;

pub const WORKING: &str = "Working";
pub const FROZEN: &str = "Frozen";
pub const LISTENING: &str = "Listening";
pub const NOT_LISTENING: &str = "Not listening";
/// Its reason for one that no watch wakes and that is reached all the same.
pub const TYPED_TO: &str = "normal for a program with no hooks: Fleet types a message into its window";
pub const NOT_SIGNED_IN: &str = "not signed in";
/// The word a person reads for a seat whose reason says [`NOT_SIGNED_IN`]: its CLI has no login, so it takes no turn.
pub const SIGNED_OUT: &str = "Not signed in";
pub const PAUSED: &str = "Paused";
pub const STUCK: &str = "Stuck";
pub const CUT_OFF: &str = "Cut off";
pub const ASLEEP: &str = "Asleep";
pub const SAVED_ONLY: &str = "Saved only";
pub const CRASHED: &str = "Crashed";
pub const GONE: &str = "Gone";
pub const UNKNOWN: &str = "Unknown";
pub const RETIRED: &str = "Retired";
/// Added and never started ([`crate::record::added_never_started`]): Gone to the walk, yet no program of it ever ran.
pub const NOT_STARTED: &str = "Not started";
pub const PARKED: &str = "Parked";
pub const ARCHIVED: &str = "Archived";
pub const UNATTENDED: &str = "Unattended";
/// A guest seat: it runs on another person's machine (`seats.guest_sessions`), so no process of it here is not a fault.
pub const ELSEWHERE: &str = "On another computer";
/// Fleet ended its process for a restart that is still under way ([`Facts::restart`]).
pub const RESTARTING: &str = "Restarting";
/// [`Facts::restart`]'s word while that restart is inside its time; any other word says it did not come back.
pub const RESTART_UNDER_WAY: &str = "under way";
/// The words a restart that did not come back is said in (crate::relaunchqueue `owed_restart`); the Agents page finds them.
pub const NOT_BACK: &str = "did not come back";

pub fn proven_stopped(state: &str) -> bool {
    [GONE, ASLEEP, SAVED_ONLY, CRASHED].iter().any(|word| word.eq_ignore_ascii_case(state.trim()))
}

/// Whether an agent in `state` is there to do its office's work; None where its state did not read, which proves neither.
pub fn held(state: &str) -> Option<bool> {
    let is = |words: &[&str]| words.iter().any(|word| word.eq_ignore_ascii_case(state.trim()));
    (!is(&["", UNKNOWN])).then(|| !is(&[GONE, PAUSED, ASLEEP, SAVED_ONLY, ARCHIVED, RETIRED, CRASHED, PARKED, NOT_STARTED]))
}

pub fn shown(state: &str) -> &str {
    match state {
        WORKING => "Burning",
        LISTENING => "Idle",
        NOT_LISTENING => "Deaf",
        PAUSED | ASLEEP => "At rest",
        SAVED_ONLY | CRASHED | GONE => "Down",
        other => other,
    }
}

/// [`shown`], where the seat's own reason is known.
pub fn shown_with_reason<'a>(state: &'a str, reason: &str) -> &'a str {
    if reason.trim_start().to_lowercase().starts_with(NOT_SIGNED_IN) { return SIGNED_OUT; }
    shown(if state == NOT_LISTENING && reason == TYPED_TO { LISTENING } else { state })
}

pub const RUNNING: &str = "running";
pub const NOT_RUNNING: &str = "gone";
pub const TURN_MID: &str = "mid";
pub const TURN_BETWEEN: &str = "between";
pub const TURN_JAMMED: &str = "jammed";
pub const TURN_ERRORED: &str = "errored";
pub const LINE_CLEAR: &str = "clear";
pub const LINE_REFUSING: &str = "refusing";
pub const LISTENER_ARMED: &str = "armed";
pub const LISTENER_NONE: &str = "none";
pub const SETTINGS_KEPT: &str = "kept";
pub const SETTINGS_MISSING: &str = "missing";
pub const UNKNOWN_WHY_CHARS: usize = 200;

pub const PROVIDER_FAILURE_PREFIX: &str = "its last turn stopped on provider error ";
pub const AGY_FAILURE_LABELS: [&str; 4] = [
    "NOT_FOUND (HTTP 404)",
    "RESOURCE_EXHAUSTED (HTTP 429)",
    "INTERNAL (HTTP 500)",
    "UNAVAILABLE (HTTP 503)",
];

pub const REPEATING_API_ERROR_PREFIX: &str = "its last turns ended on a repeating API error (";

pub const ENDED_TURNS: [&str; 2] = [TURN_BETWEEN, TURN_ERRORED];

pub const INTERRUPTED: &str = "its last turn was interrupted at its pane";
pub const INTERRUPTED_KEY: &str = "seats.interrupted_regex_by_harness";
pub const INTERRUPTED_WITHIN_KEY: &str = "seats.interrupted_within_lines";
pub const INTERRUPTED_DEFAULT_WITHIN: usize = 8;
pub const INTERRUPTED_DEFAULT_PATTERNS: [&str; 2] = [
    "claude-native=^\u{23bf}?\\s*Interrupted \u{00b7} What should Claude do instead\\?$",
    "claude-proxy=^\u{23bf}?\\s*Interrupted \u{00b7} What should Claude do instead\\?$",
];

/// Does `reason` name a provider failure the rule treats specially?
fn is_provider_failure(reason: &str) -> bool {
    AGY_FAILURE_LABELS.iter().any(|label| {
        let mut expected = String::from(PROVIDER_FAILURE_PREFIX);
        expected.push_str(label);
        reason == expected
    })
}

fn is_repeating_api_error(reason: &str) -> bool {
    reason.starts_with(REPEATING_API_ERROR_PREFIX)
}

pub fn api_error_signature(text: &str) -> String {
    const ID_LABELS: [&str; 9] = [
        "request_id", "request-id", "req_id", "trace_id", "trace-id",
        "correlation_id", "call_id", "event_id", "id",
    ];
    const ID_PREFIXES: [&str; 6] = ["req_", "msg_", "chatcmpl-", "cmpl-", "resp_", "trace_"];

    fn is_uuid(s: &str) -> bool {
        let b = s.as_bytes();
        b.len() == 36
            && b[8] == b'-'
            && b[13] == b'-'
            && b[18] == b'-'
            && b[23] == b'-'
            && b.iter().enumerate().all(|(i, &c)| {
                matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit()
            })
    }

    fn is_iso_ts(s: &str) -> bool {
        let b = s.as_bytes();
        b.len() >= 19
            && b[4] == b'-'
            && b[7] == b'-'
            && (b[10] == b't' || b[10] == b'T')
            && b[13] == b':'
            && b[16] == b':'
            && b[..4].iter().all(u8::is_ascii_digit)
    }

    let lowered = text.to_ascii_lowercase();
    let tokens: Vec<&str> = lowered.split_whitespace().collect();
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut skip_next = false;
    for tok in tokens {
        if skip_next {
            skip_next = false;
            out.push("<id>".to_owned());
            continue;
        }
        let trimmed = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | ':' | '='));
        if let Some((k, v)) = trimmed.split_once('=').or_else(|| trimmed.split_once(':')) {
            let key = k.trim_matches(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'));
            if ID_LABELS.contains(&key) {
                if v.is_empty() {
                    out.push(format!("{key}:"));
                    skip_next = true;
                } else {
                    out.push(format!("{key}:<id>"));
                }
                continue;
            }
        }
        if ID_LABELS.contains(&trimmed) {
            out.push(format!("{trimmed}:"));
            skip_next = true;
            continue;
        }
        if ID_PREFIXES.iter().any(|p| trimmed.starts_with(p) && trimmed.len() > p.len()) || is_uuid(trimmed) {
            out.push("<id>".to_owned());
            continue;
        }
        if is_iso_ts(trimmed) {
            out.push("<ts>".to_owned());
            continue;
        }
        out.push(tok.to_owned());
    }
    out.join(" ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub retired: Fact,
    pub program: Fact,
    pub paused: Fact,
    pub line: Fact,
    pub turn: Fact,
    pub listener: Fact,
    pub saved: Fact,
    pub settings: Fact,
    pub expected: Fact,
    pub stopped: Fact,
    pub frozen: Fact,
    pub harness: Fact,
    pub answered: Fact,
    pub hooks: Fact,
    pub park: Fact,
    pub hookless: Fact,
    pub archived: Fact,
    pub coordinator: Fact,
    /// It runs on another computer (crate::duty::elsewhere), so this box's census says nothing about it.
    pub elsewhere: Fact,
    /// The restart fleet ended this seat's process for, else `false`. Only the surfaces a person reads fill it
    /// (crate::duty): whatever starts or watches seats reads the process alone.
    pub restart: Fact,
    /// One line per fact whose reason a verdict may carry.
    pub details: BTreeMap<String, String>,
}

impl Default for Facts {
    fn default() -> Self {
        Self {
            retired: Fact::Unknown,
            program: Fact::Unknown,
            paused: Fact::Unknown,
            line: Fact::Unknown,
            turn: Fact::Unknown,
            listener: Fact::Unknown,
            saved: Fact::Unknown,
            settings: Fact::Unknown,
            expected: Fact::Unknown,
            stopped: Fact::Unknown,
            frozen: Fact::Unknown,
            harness: Fact::Unknown,
            answered: Fact::Unknown,
            hooks: Fact::Unknown,
            park: Fact::Bool(false),
            hookless: Fact::Bool(false),
            archived: Fact::Bool(false),
            coordinator: Fact::Bool(false),
            elsewhere: Fact::Bool(false),
            restart: Fact::Bool(false),
            details: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub state: &'static str,
    pub reason: String,
    pub unresolved: Option<&'static str>,
    pub seen: Vec<String>,
}

/// `fact is True`: a measured boolean exactly true.
fn is_true(fact: &Fact) -> bool {
    matches!(fact, Fact::Bool(true))
}

/// `fact is False`: a measured boolean exactly false.
fn is_false(fact: &Fact) -> bool {
    matches!(fact, Fact::Bool(false))
}

/// `fact == UNKNOWN`: no instrument read it.
fn unread(fact: &Fact) -> bool {
    matches!(fact, Fact::Unknown)
}

/// `fact == <word>`: a measured word equal to `word`.
fn is_word(fact: &Fact, word: &str) -> bool {
    matches!(fact, Fact::Word(measured) if measured == word)
}

/// `" ".join(str(value or "").split())`, truncated to [`UNKNOWN_WHY_CHARS`] characters.
fn one_line(text: &str) -> String {
    crate::pytext::one_line(text).chars().take(UNKNOWN_WHY_CHARS).collect()
}

/// The classifier's audit `take(name)`: push `name=value` onto `seen`, return the fact.
fn take<'a>(seen: &mut Vec<String>, name: &'static str, fact: &'a Fact) -> &'a Fact {
    seen.push(format!("{name}={fact}"));
    fact
}

impl Facts {
    /// The rule, top-down, first match wins. Pure: no I/O, no clock, never panics on ordinary facts.
    pub fn classify(&self) -> Verdict {
        let det = &self.details;
        let mut seen: Vec<String> = Vec::new();
        let mut unread_line: Option<String> = None;

        macro_rules! at {
            ($state:expr, $reason:expr) => {{
                let mut reason: String = $reason;
                if let Some(note) = &unread_line {
                    reason.push_str(&format!(
                        "; line not read ({note}), but {}",
                        det.get("answered")
                            .map(String::as_str)
                            .unwrap_or("its own hooks saw a call")
                    ));
                }
                Verdict {
                    state: $state,
                    reason,
                    unresolved: None,
                    seen: seen.clone(),
                }
            }};
        }

        macro_rules! unresolved {
            ($name:expr) => {{
                let why = one_line(det.get($name).map(String::as_str).unwrap_or(""));
                let tail = if why.is_empty() {
                    String::new()
                } else {
                    format!(" - {why}")
                };
                let trail = if seen.is_empty() {
                    "nothing".to_owned()
                } else {
                    seen.join("; ")
                };
                Verdict {
                    state: UNKNOWN,
                    reason: format!("could not resolve {}{tail} (seen: {trail})", $name),
                    unresolved: Some($name),
                    seen: seen.clone(),
                }
            }};
        }

        if unread(take(&mut seen, "retired", &self.retired)) {
            return unresolved!("retired");
        }
        if self.retired.truthy() {
            return at!(
                RETIRED,
                det.get("retired")
                    .cloned()
                    .unwrap_or_else(|| "a retirement record stands".to_owned())
            );
        }
        if unread(take(&mut seen, "archived", &self.archived)) {
            return unresolved!("archived");
        }
        if self.archived.truthy() {
            return at!(
                ARCHIVED,
                det.get("archived")
                    .cloned()
                    .unwrap_or_else(|| "an archive record stands".to_owned())
            );
        }
        if unread(take(&mut seen, "park", &self.park)) {
            return unresolved!("park");
        }
        if self.park.truthy() {
            return at!(
                PARKED,
                det.get("park")
                    .cloned()
                    .unwrap_or_else(|| "a seat wall park holds it".to_owned())
            );
        }
        // Before the program fact: an absent or unread process here is no news about a seat that runs elsewhere.
        if self.elsewhere.truthy() && !is_word(&self.program, RUNNING) {
            take(&mut seen, "elsewhere", &self.elsewhere);
            return at!(ELSEWHERE, det.get("elsewhere").cloned().unwrap_or_else(|| "it runs on another computer".to_owned()));
        }
        // In the seconds where the new process is born and not yet told apart, the restart explains the unread program.
        if matches!(self.program, Fact::Unknown) && self.restart.as_word() == Some(RESTART_UNDER_WAY) {
            take(&mut seen, "restart", &self.restart);
            return at!(RESTARTING, det.get("restart").cloned().unwrap_or_default());
        }
        if unread(take(&mut seen, "program", &self.program)) {
            return unresolved!("program");
        }
        if is_word(&self.program, NOT_RUNNING) {
            // A process fleet ended to start it again is that restart, not a crash or a sleep.
            if let Fact::Word(word) = &self.restart {
                let state = if word == RESTART_UNDER_WAY { RESTARTING } else { CRASHED };
                take(&mut seen, "restart", &self.restart);
                return at!(state, det.get("restart").cloned().unwrap_or_default());
            }
            if unread(take(&mut seen, "expected", &self.expected)) {
                return unresolved!("expected");
            }
            if self.expected.truthy() {
                if unread(take(&mut seen, "stopped", &self.stopped)) {
                    return unresolved!("stopped");
                }
                if !self.stopped.truthy() {
                    return at!(
                        CRASHED,
                        format!(
                            "meant to be awake (it ran this boot or stood in the last pre-boot live set) and its program is dead{}",
                            wake_note(self)
                        )
                    );
                }
            }
            let stop = det.get("stop").map(|words| format!("{words}; ")).unwrap_or_default();
            if unread(take(&mut seen, "saved", &self.saved)) {
                return unresolved!("saved");
            }
            if !self.saved.truthy() {
                return at!(GONE, format!("{stop}nothing is saved to resume"));
            }
            if unread(take(&mut seen, "settings", &self.settings)) {
                return unresolved!("settings");
            }
            // The seat's folder is gone: a start refuses it (duty/start.rs `folder_gone`), whatever is saved.
            if let Some(why) = det.get("folder") {
                let kept = is_word(&self.settings, SETTINGS_KEPT);
                return at!(if kept { ASLEEP } else { SAVED_ONLY }, format!("{stop}saved, but {why}"));
            }
            if is_word(&self.settings, SETTINGS_KEPT) {
                return at!(ASLEEP, format!("{stop}saved, and the settings it ran with are kept, so a wake restores it exactly"));
            }
            return at!(SAVED_ONLY, format!("{stop}saved, but its settings are not kept, so a resume lands on today's defaults"));
        }
        if unread(take(&mut seen, "paused", &self.paused)) {
            return unresolved!("paused");
        }
        if self.paused.truthy() {
            if unread(take(&mut seen, "coordinator", &self.coordinator)) {
                return unresolved!("coordinator");
            }
            if self.coordinator.truthy() {
                return at!(
                    UNATTENDED,
                    format!(
                        "{}; and {}",
                        det.get("coordinator")
                            .map(String::as_str)
                            .unwrap_or("its coordinator has exited"),
                        det.get("paused")
                            .map(String::as_str)
                            .unwrap_or("the owner paused it")
                    )
                );
            }
            return at!(
                PAUSED,
                det.get("paused")
                    .cloned()
                    .unwrap_or_else(|| "the owner paused it".to_owned())
            );
        }
        if self.frozen.truthy() {
            return at!(
                FROZEN,
                det.get("frozen")
                    .cloned()
                    .unwrap_or_else(|| "frozen in its turn on a dated wall".to_owned())
            );
        }
        if self.coordinator.truthy() {
            if unread(take(&mut seen, "turn", &self.turn)) {
                return unresolved!("turn");
            }
            if is_word(&self.turn, TURN_MID) {
                return at!(
                    WORKING,
                    format!(
                        "taking a turn right now, but {}",
                        det.get("coordinator")
                            .map(String::as_str)
                            .unwrap_or("its coordinator has exited")
                    )
                );
            }
            return at!(
                UNATTENDED,
                det.get("coordinator").cloned().unwrap_or_else(|| {
                    "its coordinator has exited, so no queue reader wakes it".to_owned()
                })
            );
        }
        if unread(take(&mut seen, "frozen", &self.frozen)) {
            return unresolved!("frozen");
        }
        if unread(take(&mut seen, "line", &self.line)) {
            if !is_true(take(&mut seen, "answered", &self.answered)) {
                return unresolved!("line");
            }
            unread_line = Some(one_line(
                det.get("line")
                    .map(String::as_str)
                    .unwrap_or("no line instrument answered"),
            ));
        }
        if is_word(&self.line, LINE_REFUSING) {
            return at!(
                CUT_OFF,
                match det.get("line") {
                    Some(detail) => format!("its account or service refuses it: {detail}"),
                    None => "its account or service refuses it".to_owned(),
                }
            );
        }
        if let Some(interrupted) = det.get("interrupted").filter(|s| !s.is_empty()) { return at!(NOT_LISTENING, interrupted.clone()); }
        if unread(take(&mut seen, "turn", &self.turn)) {
            return unresolved!("turn");
        }
        if is_word(&self.turn, TURN_JAMMED) {
            if let Some(detail) = det.get("turn").filter(|d| d.trim_start().to_lowercase().starts_with(NOT_SIGNED_IN)) {
                return at!(STUCK, detail.clone());
            }
            return at!(STUCK, turn_detail("in a turn that is not moving", det));
        }
        if is_word(&self.turn, TURN_MID) {
            // A turn its hooks ended with work still in flight names the signal that decided it (crate::working).
            if let Some(working) = det.get("turn").filter(|w| w.starts_with(crate::working::LEAD)) {
                return at!(WORKING, format!("taking a turn right now: {working}"));
            }
            return at!(WORKING, "taking a turn right now".to_owned());
        }
        if is_word(&self.turn, TURN_ERRORED) {
            if let Some(detail) = det.get("turn") {
                if is_provider_failure(detail) || is_repeating_api_error(detail) || crate::health::is_folder_gone_reading(detail) {
                    return at!(NOT_LISTENING, detail.clone());
                }
            }
        }
        if unread(take(&mut seen, "listener", &self.listener)) {
            return unresolved!("listener");
        }
        if is_word(&self.listener, LISTENER_ARMED) {
            let mut said = det.get("listener").cloned();
            if is_word(&self.turn, TURN_ERRORED) {
                if let Some(detail) = det.get("turn") {
                    said = Some(match said {
                        Some(listener) if !listener.is_empty() => format!("{listener}; {detail}"),
                        _ => detail.clone(),
                    });
                }
            }
            let suffix = match said {
                Some(text) if !text.is_empty() => format!(": {text}"),
                _ => String::new(),
            };
            return at!(
                LISTENING,
                format!("between turns, and a message wakes it by itself{suffix}")
            );
        }
        if is_word(&self.turn, TURN_ERRORED) {
            return at!(
                NOT_LISTENING,
                turn_detail("its last turn ended on an API error, not a completion", det)
            );
        }
        if is_true(&self.hookless) {
            return at!(
                NOT_LISTENING,
                det.get("unreachable").cloned().unwrap_or_else(|| TYPED_TO.to_owned())
            );
        }
        if let Some(broken) = det.get("beaconless") {
            return at!(NOT_LISTENING, broken.clone());
        }
        at!(
            NOT_LISTENING,
            "between turns, and nothing wakes it by itself".to_owned()
        )
    }
}

fn wake_note(facts: &Facts) -> String {
    if let Some(why) = facts.details.get("folder").filter(|_| is_true(&facts.saved)) {
        return format!("; saved, but {why}");
    }
    if is_true(&facts.saved) && is_word(&facts.settings, SETTINGS_KEPT) {
        return "; saved with its settings kept, so a wake restores it exactly".to_owned();
    }
    if is_true(&facts.saved) && is_word(&facts.settings, SETTINGS_MISSING) {
        return "; saved, but a wake lands on today's defaults".to_owned();
    }
    if is_false(&facts.saved) {
        return "; nothing is saved to resume".to_owned();
    }
    String::new()
}

/// A reason with an optional `: detail` suffix from the turn fact's own note.
fn turn_detail(base: &str, det: &BTreeMap<String, String>) -> String {
    match det.get("turn") {
        Some(detail) => format!("{base}: {detail}"),
        None => base.to_owned(),
    }
}

const CLAUDE_PROMPT: char = '\u{276f}';
fn is_rule_row(row: &str) -> bool { row.trim().starts_with("\u{2500}\u{2500}\u{2500}") }
pub(crate) fn is_spinner_glyph(c: char) -> bool {
    ('\u{2800}'..='\u{28ff}').contains(&c) || matches!(c, '\u{00b7}' | '\u{2722}' | '\u{2733}' | '\u{2736}' | '\u{273b}' | '\u{273d}')
}

pub fn interrupted_screen(tail: &str, pattern: &str, within: usize) -> Option<String> {
    if within == 0 || pattern.is_empty() { return None; }
    let rx = fleetd_infra::regex::python(pattern).ok()?;
    let rows: Vec<&str> = tail.lines().map(str::trim_end).collect();
    let top = (1..rows.len()).rev().find(|&i| rows[i].trim_start().starts_with(CLAUDE_PROMPT) && is_rule_row(rows[i - 1]))? - 1;
    let above: Vec<&str> = rows[..top].iter().map(|r| r.trim()).filter(|r| !r.is_empty() && !is_rule_row(r)).collect();
    for row in above[above.len().saturating_sub(within)..].iter().rev() {
        if row.chars().next().is_some_and(is_spinner_glyph) || row.starts_with(CLAUDE_PROMPT) || row.starts_with('>') { return None; }
        let norm: String = row.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).collect();
        if let Some(hit) = rx.find(norm.trim()) { return Some(one_line(hit.as_str())); }
    }
    None
}

/// Whether `interrupted_detail` can match for `(harness, turn, patterns, within)` and therefore needs a pane tail.
pub fn interrupted_needs_tail(harness: &str, turn: &Fact, patterns: &[String], within: usize) -> bool {
    within > 0
        && (unread(turn) || is_word(turn, TURN_MID))
        && patterns
            .iter()
            .filter_map(|w| w.split_once('='))
            .any(|(h, p)| h.trim() == harness && !p.trim().is_empty())
}

pub fn interrupted_detail(harness: &str, turn: &Fact, turn_why: &str, tail: Option<&str>, patterns: &[String], within: usize) -> Option<String> {
    if !(unread(turn) || is_word(turn, TURN_MID)) { return None; }
    let pattern = patterns.iter().filter_map(|w| w.split_once('=')).filter(|(h, p)| h.trim() == harness && !p.trim().is_empty()).map(|(_, p)| p.trim()).next_back()?;
    let banner = interrupted_screen(tail?, pattern, within)?;
    Some(format!("{INTERRUPTED}: '{banner}' is the newest line over its composer and its hooks recorded no turn end (turn: {turn_why}), so a row queues behind it and nothing wakes it until a line is typed"))
}

#[cfg(test)]
mod tests {
    use super::{shown_with_reason, CRASHED, Fact, Facts, NOT_LISTENING, NOT_SIGNED_IN, SIGNED_OUT, STUCK, TURN_JAMMED, TYPED_TO};

    #[test]
    fn a_typed_to_seat_reads_idle_and_every_other_reason_reads_deaf() {
        assert_eq!(shown_with_reason(NOT_LISTENING, TYPED_TO), "Idle");
        assert_eq!(shown_with_reason(NOT_LISTENING, CRASHED), "Deaf");
        assert_eq!(shown_with_reason(NOT_LISTENING, ""), "Deaf");
    }

    #[test]
    fn a_jammed_turn_whose_reading_is_a_sign_in_page_reads_not_signed_in_not_stuck() {
        let signed_out = format!("{NOT_SIGNED_IN}: codex stands at its own sign-in page, so nothing it is given reaches a model.");
        let verdict = classify_jammed(&signed_out);
        assert_eq!(verdict.state, STUCK, "the state word stays Stuck: {:?}", verdict);
        assert_eq!(shown_with_reason(verdict.state, &verdict.reason), SIGNED_OUT, "the list must read Not signed in");
        assert!(verdict.reason.starts_with(NOT_SIGNED_IN), "the reason leads with the sign-in sentence: {}", verdict.reason);
        // A jam that is not a sign-in keeps its base reason.
        let verdict = classify_jammed("its spinner timer is frozen");
        assert_eq!(verdict.state, STUCK, "{:?}", verdict);
        assert_eq!(shown_with_reason(verdict.state, &verdict.reason), STUCK, "{:?}", verdict);
        assert_eq!(verdict.reason, "in a turn that is not moving: its spinner timer is frozen", "{}", verdict.reason);
    }

    /// The verdict [`Facts::classify`] reads for a seat whose turn is jammed with `why`: every fact before the turn
    /// answered, as the walk reads it.
    fn classify_jammed(why: &str) -> super::Verdict {
        let mut facts = Facts::default();
        for slot in [&mut facts.retired, &mut facts.archived, &mut facts.park, &mut facts.paused, &mut facts.frozen, &mut facts.coordinator, &mut facts.answered] {
            *slot = Fact::Bool(false);
        }
        facts.program = Fact::word(crate::state::RUNNING);
        facts.listener = Fact::word(crate::state::LISTENER_ARMED);
        facts.line = Fact::word(crate::state::LINE_CLEAR);
        facts.turn = Fact::word(TURN_JAMMED);
        facts.details.insert("turn".into(), why.to_owned());
        facts.classify()
    }
}
