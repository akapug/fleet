//! `state` — B2: the seat state rule, one pure classifier over measured facts (MAP.md section 4,
//! budget 900).
//!
//! Ported from gen3 `fleetd/seats/state.py` `classify` (`ce667d6876ee6a8f0c44e1ebc5891ec840e08d34`,
//! lines 70-182). The rule is top-down, first match wins, and never returns `None`: a fact no
//! instrument read is `Unknown`, and the seat is `Unknown` with that fact named. It has NO I/O and
//! reads no clock: the clock belongs to the facts assembly (the `record`/`home` lanes), which passes
//! `now` when it decides whether a rest or freeze is still in force. `classify` takes only the facts,
//! so it is deterministic and testable.
//!
//! The parity fixture `tests/state_cases.json` holds the state word, reason, unresolved fact and
//! `seen` audit trail the REAL gen3 classifier produced for each case; `tests/state_parity.rs` diffs
//! this port against every one of them.
//!
//! One intentional behaviour carried whole: gen3 tests `if facts.frozen:` and `if facts.coordinator:`
//! BEFORE it tests those facts for `Unknown`. Because the Python `UNKNOWN` sentinel is the string
//! `"Unknown"`, which is truthy, an unread freeze reads `Frozen` and an unread coordinator reads
//! `Unattended` (see `unread-frozen-is-frozen`, `unread-coordinator-unattended` in the fixture). That
//! is the judge's behaviour; this port keeps it rather than "fixing" it.

use crate::Fact;
use std::collections::BTreeMap;

/// The state words, exactly as gen3 `state.py` spells them (lines 26-31).
pub const WORKING: &str = "Working";
pub const FROZEN: &str = "Frozen";
pub const LISTENING: &str = "Listening";
pub const NOT_LISTENING: &str = "Not listening";
pub const PAUSED: &str = "Paused";
pub const STUCK: &str = "Stuck";
pub const CUT_OFF: &str = "Cut off";
pub const ASLEEP: &str = "Asleep";
pub const SAVED_ONLY: &str = "Saved only";
pub const CRASHED: &str = "Crashed";
pub const GONE: &str = "Gone";
pub const UNKNOWN: &str = "Unknown";
pub const RETIRED: &str = "Retired";
pub const PARKED: &str = "Parked";
pub const ARCHIVED: &str = "Archived";
pub const UNATTENDED: &str = "Unattended";

/// The rule's own value words (gen3 `state.py` lines 32-49).
/// Whether a verdict word proves the seat stopped: only the four verdicts [`Facts::classify`] gives under
/// `program == NOT_RUNNING` (`Gone`, `Asleep`, `Saved only`, `Crashed`). A running verdict, custody (`Parked`,
/// `Retired`, `Archived`) and `Unknown` never read stopped, so nothing archives a seat on them.
pub fn proven_stopped(state: &str) -> bool {
    [GONE, ASLEEP, SAVED_ONLY, CRASHED].iter().any(|word| word.eq_ignore_ascii_case(state.trim()))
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
pub const HARNESS_CURRENT: &str = "current";
pub const HARNESS_PENDING: &str = "update pending";

/// The most of a fact's reason an `Unknown` verdict carries, on one line (gen3 line 57).
pub const UNKNOWN_WHY_CHARS: usize = 200;

/// The provider-error labels whose reason reads `Not listening` rather than beside an armed waiter
/// (gen3 lines 44-46: `_PROVIDER_FAILURE + AGY_FAILURE_LABELS`).
pub const PROVIDER_FAILURE_PREFIX: &str = "its last turn stopped on provider error ";
pub const AGY_FAILURE_LABELS: [&str; 4] = [
    "NOT_FOUND (HTTP 404)",
    "RESOURCE_EXHAUSTED (HTTP 429)",
    "INTERNAL (HTTP 500)",
    "UNAVAILABLE (HTTP 503)",
];

/// The turn states that are an ENDING (gen3 line 42).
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

/// One seat's facts, every field a measured [`Fact`] (gen3 `Facts`, lines 50-54).
///
/// Defaults match gen3's namedtuple: the last four facts (park, hookless, archived, coordinator) are
/// a measured `false` — a seat with no park, archive or coordinator record is the ordinary case —
/// and every other fact is `Unknown`.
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
            details: BTreeMap::new(),
        }
    }
}

/// The classifier's answer (gen3 `Verdict`, line 55): the state word, the reason, the fact that could
/// not be resolved (when the state is `Unknown`), and the audit trail of facts it examined.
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
    ///
    /// Citations name gen3 `fleetd/seats/state.py` (`ce667d6876`) lines per branch.
    pub fn classify(&self) -> Verdict {
        let det = &self.details;
        let mut seen: Vec<String> = Vec::new();
        // At most one entry: a line no instrument read, answered by a call the seat's own hooks saw
        // (gen3 line 84).
        let mut unread_line: Option<String> = None;

        // `at(state, reason)` (gen3 87-89): a decided verdict, appended with the unread-line note and
        // taking the audit trail as it stands.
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

        // `unknown(name)` (gen3 78-83): the state is Unknown, the fact named, the audit as it stands.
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

        // retired (gen3 91-94)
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
        // archived (gen3 95-98)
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
        // park (gen3 99-102)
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
        // program (gen3 103-122)
        if unread(take(&mut seen, "program", &self.program)) {
            return unresolved!("program");
        }
        if is_word(&self.program, NOT_RUNNING) {
            // expected (gen3 106-113)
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
            // saved / settings (gen3 114-122)
            if unread(take(&mut seen, "saved", &self.saved)) {
                return unresolved!("saved");
            }
            if !self.saved.truthy() {
                return at!(GONE, "nothing is saved to resume".to_owned());
            }
            if unread(take(&mut seen, "settings", &self.settings)) {
                return unresolved!("settings");
            }
            if is_word(&self.settings, SETTINGS_KEPT) {
                return at!(
                    ASLEEP,
                    "saved, and the settings it ran with are kept, so a wake restores it exactly"
                        .to_owned()
                );
            }
            return at!(
                SAVED_ONLY,
                "saved, but its settings are not kept, so a resume lands on today's defaults"
                    .to_owned()
            );
        }
        // paused (gen3 123-133)
        if unread(take(&mut seen, "paused", &self.paused)) {
            return unresolved!("paused");
        }
        if self.paused.truthy() {
            // A standing pause whose coordinator has exited is Unattended, not Paused (gen3 125-133).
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
        // frozen, by truthiness BEFORE the unread check (gen3 134-137; `Unknown` is truthy).
        if self.frozen.truthy() {
            return at!(
                FROZEN,
                det.get("frozen")
                    .cloned()
                    .unwrap_or_else(|| "frozen in its turn on a dated wall".to_owned())
            );
        }
        // coordinator (gen3 138-147)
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
        // frozen unread check (gen3 148-149)
        if unread(take(&mut seen, "frozen", &self.frozen)) {
            return unresolved!("frozen");
        }
        // line (gen3 150-156): an answered call covers an unread line instrument, but not a refusal.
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
        // interrupted (gen3 8163df591252): classify-only detail; self.turn keeps the hooks' answer.
        if let Some(interrupted) = det.get("interrupted").filter(|s| !s.is_empty()) { return at!(NOT_LISTENING, interrupted.clone()); }
        // turn (gen3 157-164)
        if unread(take(&mut seen, "turn", &self.turn)) {
            return unresolved!("turn");
        }
        if is_word(&self.turn, TURN_JAMMED) {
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
                if is_provider_failure(detail) {
                    return at!(NOT_LISTENING, detail.clone());
                }
            }
        }
        // listener (gen3 165-173)
        if unread(take(&mut seen, "listener", &self.listener)) {
            return unresolved!("listener");
        }
        if is_word(&self.listener, LISTENER_ARMED) {
            // An API-error ending is named beside the waiter, never instead of it (gen3 168-173).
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
        // an errored turn with no waiter (gen3 174-176)
        if is_word(&self.turn, TURN_ERRORED) {
            return at!(
                NOT_LISTENING,
                turn_detail("its last turn ended on an API error, not a completion", det)
            );
        }
        // hookless (gen3 177-181; 0bc7bfc1da82: a seat whose pane's box the typer cannot read is reached by no pane line
        // either, so that reason leads and the state word stays).
        if is_true(&self.hookless) {
            return at!(
                NOT_LISTENING,
                det.get("unreachable").cloned().unwrap_or_else(|| "no hook: woken only by a pane line".to_owned())
            );
        }
        if let Some(broken) = det.get("beaconless") {
            return at!(NOT_LISTENING, broken.clone());
        }
        // gen3 182
        at!(
            NOT_LISTENING,
            "between turns, and nothing wakes it by itself".to_owned()
        )
    }
}

/// `_wake_note(facts)` (gen3 lines 60-66): a suffix describing what a wake would restore.
fn wake_note(facts: &Facts) -> String {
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
fn is_spinner_glyph(c: char) -> bool {
    ('\u{2800}'..='\u{28ff}').contains(&c) || matches!(c, '\u{00b7}' | '\u{2722}' | '\u{2733}' | '\u{2736}' | '\u{273b}' | '\u{273d}')
}

/// gen3 `state.py::interrupted_screen(tail, pattern, within)` (6cf67e2d6335 + 8163df591252).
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

/// gen3 `state.py::Seats.interrupted` (8163df591252): classify-only detail; never mutates `turn`.
pub fn interrupted_detail(harness: &str, turn: &Fact, turn_why: &str, tail: Option<&str>, patterns: &[String], within: usize) -> Option<String> {
    if !(unread(turn) || is_word(turn, TURN_MID)) { return None; }
    let pattern = patterns.iter().filter_map(|w| w.split_once('=')).filter(|(h, p)| h.trim() == harness && !p.trim().is_empty()).map(|(_, p)| p.trim()).next_back()?;
    let banner = interrupted_screen(tail?, pattern, within)?;
    Some(format!("{INTERRUPTED}: '{banner}' is the newest line over its composer and its hooks recorded no turn end (turn: {turn_why}), so a row queues behind it and nothing wakes it until a line is typed"))
}
