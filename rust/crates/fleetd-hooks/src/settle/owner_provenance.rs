//! Session-bound owner-prompt classification for the transcript backfill.

use fleetd_infra::filecache::FileStamp;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use fleetd_infra::heap::Reading;
use fleetd_infra::programtext::{fleet_nudge, UPKEEP_WIRES};
pub(crate) use fleetd_infra::programtext::{machine_words, opens_a_machine_envelope, paste_inner, poster_mark};
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

use super::{py_str, truthy};

type Object = Map<String, Value>;
type Settings = BTreeMap<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provenance {
    Owner,
    Machine,
    Unknown,
}

/// promptshape.py `OWNER_PROMPT_SOURCES`: the promptSource stamps of the owner's own pane keys. The one list every owner
/// reader (the record's writers, the power-compact carry, the turn door) reads.
pub(crate) const OWNER_PROMPT_SOURCES: &[&str] = &["typed", "queued", "suggestion_accepted"];
const TYPED_WINDOW_S: f64 = 3600.0;
const RELAY_WINDOW_S: f64 = 600.0;

/// Python's `str.isspace` for one character (Rust's white space plus the four separators U+001C..U+001F).
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn lstrip(s: &str) -> &str {
    s.trim_start_matches(py_space)
}

/// `" ".join(s.split())`.
fn folded(s: &str) -> String {
    s.split(py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

fn text<'a>(d: &'a Object, key: &str) -> Option<&'a str> {
    d.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

pub(crate) fn upkeep_prompt(s: &str, settings: &Settings) -> bool {
    let mut t = lstrip(s);
    if let Some(rest) = t.strip_prefix("[from ") {
        if let Some(close) = rest.find(']').filter(|&c| c > 0) {
            t = lstrip(&rest[close + 1..]);
        }
    }
    UPKEEP_WIRES.iter().any(|w| t.starts_with(w)) || first_turn(t, settings) || boot_line_wire(t)
}

fn boot_line_wire(t: &str) -> bool {
    let template = folded(&fleetd_seats::panewake_watches::boot_line("{seat}"));
    let Some((head, tail)) = template.split_once("{seat}") else { return false };
    let Some(rest) = t.strip_prefix(head) else { return false };
    let Some(seat) = rest.strip_suffix(tail) else { return false };
    !seat.is_empty() && !seat.contains(py_space)
}

/// The fewest literal characters a first-turn template's lead holds before it is read as fleet's mark: a lead shorter
/// than this (a template that opens on a placeholder, or one cut down to a word) recognises nothing.
const FIRST_TURN_LEAD_MIN: usize = 24;

/// One piece of a first-turn template's lead: its literal words, or the seat's name (`{seat}`).
enum Lead<'a> {
    Words(&'a str),
    Seat,
}

/// Do these words open with a start's first turn as fleetd-seats composes it (`fleet_wake.first_turn_line` or `fleet_wake.spawn_first_turn_line`, else the default fleetd_seats::duty::FIRST_TURN_LINES names; duty.rs `first_turn_of` folds its whitespace)?
fn first_turn(words: &str, settings: &Settings) -> bool {
    let words = folded(words);
    fleetd_seats::duty::FIRST_TURN_LINES.iter().any(|(key, default)| {
        let template = settings.get(*key).and_then(Value::as_str).unwrap_or(default);
        lead_matches(&folded(template), &words)
    })
}

fn lead_matches(template: &str, words: &str) -> bool {
    let mut lead = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let Some(len) = rest[open + 1..].find('}') else { break };
        let name = &rest[open + 1..open + 1 + len];
        if !name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') || name.is_empty() {
            break;
        }
        lead.push(Lead::Words(&rest[..open]));
        if name != "seat" {
            rest = "";
            break;
        }
        lead.push(Lead::Seat);
        rest = &rest[open + len + 2..];
    }
    if !rest.is_empty() {
        lead.push(Lead::Words(rest));
    }
    if let Some(Lead::Words(last)) = lead.last_mut() {
        *last = last.trim_end();
    }
    let literal: usize = lead.iter().map(|p| if let Lead::Words(w) = p { w.chars().count() } else { 0 }).sum();
    if literal < FIRST_TURN_LEAD_MIN {
        return false;
    }
    let mut at = words;
    let mut pieces = lead.iter().peekable();
    while let Some(piece) = pieces.next() {
        match piece {
            Lead::Words(w) => match at.strip_prefix(w) {
                Some(after) => at = after,
                None => return false,
            },
            Lead::Seat => {
                let end = match pieces.peek() {
                    Some(Lead::Words(next)) if !next.is_empty() => match at.find(next) {
                        Some(n) => n,
                        None => return false,
                    },
                    _ => at.find(py_space).unwrap_or(at.len()),
                };
                if end == 0 || at[..end].contains(py_space) {
                    return false;
                }
                at = &at[end..];
            }
        }
    }
    true
}

/// promptshape.py `prompt_words`: a non-empty string, or the text blocks joined when every block is text or a pasted image.
pub(crate) fn prompt_words(content: Option<&Value>) -> Option<String> {
    let words = match content? {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let pane = |b: &Value| match b.get("type").and_then(Value::as_str) {
                Some("text") => b.get("text").is_some_and(Value::is_string),
                Some("image") => true,
                _ => false,
            };
            if blocks.is_empty() || !blocks.iter().all(pane) {
                return None;
            }
            let texts: Vec<&str> = blocks.iter().filter_map(|b| (b["type"] == "text").then(|| b["text"].as_str()).flatten()).collect();
            texts.join("\n")
        }
        _ => return None,
    };
    (!words.trim_matches(py_space).is_empty()).then_some(words)
}

/// promptshape.py `pane_prompt_session`: affirmative native human-pane input.
fn pane_prompt(d: &Object) -> bool {
    let msg = d.get("message").and_then(Value::as_object);
    d.get("type").and_then(Value::as_str) == Some("user")
        && !["isSidechain", "isMeta", "isCompactSummary", "isSynthetic", "agentId", "agent_id"].iter().any(|k| d.get(*k).is_some_and(truthy))
        && d.get("origin").and_then(Value::as_object).and_then(|o| o.get("kind")).and_then(Value::as_str) == Some("human")
        && d.get("promptSource").and_then(Value::as_str).is_some_and(|s| OWNER_PROMPT_SOURCES.contains(&s))
        && text(d, "sessionId").is_some()
        && msg.and_then(|m| m.get("role")).and_then(Value::as_str) == Some("user")
        && !d.contains_key("toolUseResult")
        && prompt_words(msg.and_then(|m| m.get("content"))).is_some_and(|w| !opens_a_machine_envelope(&w))
}

/// drain.py `_injected_prompt`: a record the harness marks machine-originated, or whose words carry fleet's poster mark.
pub(crate) fn injected_prompt(d: &Object) -> bool {
    let kind = d.get("origin").and_then(Value::as_object).and_then(|o| o.get("kind"));
    if d.get("isMeta") == Some(&Value::Bool(true))
        || d.get("promptSource").and_then(Value::as_str) == Some("system")
        || kind.is_some_and(|k| truthy(k) && k.as_str() != Some("human"))
    {
        return true;
    }
    let message = d.get("message").and_then(Value::as_object).unwrap_or(d);
    match message.get("content") {
        Some(Value::String(s)) => poster_mark(s),
        Some(Value::Array(blocks)) => {
            poster_mark(&blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"))
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HookPrompt {
    /// The record whose promptId is this hook's holds these exact words, and it is the owner's.
    Owner,
    /// Not his: a machine-stamped hook, a record that is not his or holds other words, or a machine envelope.
    Other,
    /// Words that could be his whose record is not written yet (or does not read): the Stop settles it.
    Unwritten,
}

/// The tail window of the hook's own transcript is read once, bounded by `punt.prompt_tail_bytes` (8 MiB shipped), and
/// searched for this hook's promptId; nothing else is read unless that record is found (then fleet's send ledgers).
pub(crate) fn hook_prompt(hook: &Object, prompt_text: &str, global: &Path, settings: &Settings) -> HookPrompt {
    let field = |k: &str| hook.get(k).and_then(Value::as_str);
    let machine = injected_prompt(hook)
        || ["isSynthetic", "isSidechain", "isCompactSummary", "agentId", "agent_id"].iter().any(|k| hook.get(*k).is_some_and(truthy))
        || hook.contains_key("agent_id")
        || hook.contains_key("agentId")
        || (!matches!(hook.get("turnOrigin"), None | Some(Value::Null)) && field("turnOrigin") != Some("human"))
        || (!matches!(hook.get("hook_event_name"), None | Some(Value::Null)) && field("hook_event_name") != Some("UserPromptSubmit"))
        || prompt_text.trim_matches(py_space).is_empty()
        || opens_a_machine_envelope(prompt_text)
        || poster_mark(prompt_text);
    if machine {
        return HookPrompt::Other;
    }
    let Some(session) = field("session_id").filter(|s| !s.is_empty()) else { return HookPrompt::Unwritten };
    let Some(path) = field("transcript_path").filter(|p| p.rsplit('/').next() == Some(format!("{session}.jsonl").as_str())) else {
        return HookPrompt::Unwritten;
    };
    let Some(ident) = field("prompt_id").filter(|s| !s.is_empty()) else { return HookPrompt::Unwritten };
    let limit = settings
        .get("punt.prompt_tail_bytes")
        .or_else(|| crate::facts::catalog_default("punt.prompt_tail_bytes"))
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)))
        .unwrap_or(8 << 20);
    if limit <= 0 {
        return HookPrompt::Unwritten;
    }
    let record = match crate::transcript_tail::find_prompt_in_tail(Path::new(path), limit as u64, ident, settings) {
        crate::transcript_tail::PromptLookup::Found { doc, .. } => {
            if doc.get("sessionId").and_then(Value::as_str) != Some(session) {
                return HookPrompt::Other;
            }
            doc
        }
        crate::transcript_tail::PromptLookup::NotFound { .. } => return HookPrompt::Unwritten,
        crate::transcript_tail::PromptLookup::Fallback => {
            let Ok(tail) = crate::transcript_tail::read_tail(Path::new(path), limit as u64, settings) else {
                return HookPrompt::Unwritten;
            };
            let (raw, truncated) = (tail.as_slice(), tail.truncated);
            // Only whole lines are read: a window cut mid-line at its start (the tail) or its end (a record still being
            // written) drops that line. The whole lines are searched as text (core's substring search), never a byte-window
            // compare per offset: an 8 MiB tail with no record yet is the common case at hook time.
            let (begin, end) = crate::transcript_tail::complete_line_bounds(raw, truncated);
            let Ok(lines) = std::str::from_utf8(&raw[begin..end]) else { return HookPrompt::Unwritten };
            let mut found = None;
            for (at, _) in lines.match_indices(ident) {
                let lo = lines[..at].rfind('\n').map_or(0, |p| p + 1);
                let hi = lines[at..].find('\n').map_or(lines.len(), |p| at + p);
                let line_str = &lines[lo..hi];
                if pyjson::loads_strict(line_str).is_none() {
                    return HookPrompt::Unwritten;
                }
                let Ok(Value::Object(d)) = serde_json::from_str::<Value>(line_str) else { continue };
                if d.get("promptId").and_then(Value::as_str) == Some(ident) {
                    if d.get("sessionId").and_then(Value::as_str) != Some(session) {
                        return HookPrompt::Other;
                    }
                    found = Some(d);
                    break;
                }
            }
            let Some(record) = found else { return HookPrompt::Unwritten };
            record
        }
    };
    let Some(msg) = record.get("message").and_then(Value::as_object) else { return HookPrompt::Other };
    let words = |v: Option<&Value>| match v {
        Some(x) if truthy(x) => py_str(x),
        _ => String::new(),
    };
    let same_words = match msg.get("content") {
        Some(Value::String(s)) => s == prompt_text,
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_object).map(|b| words(b.get("text"))).collect::<Vec<_>>().join("\n") == prompt_text,
        _ => false,
    };
    if same_words && Ledgers::new(global, settings).is_proven_owner(&record) {
        HookPrompt::Owner
    } else {
        HookPrompt::Other
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopTurnProvenance {
    Owner,
    Machine,
    Unknown,
}

fn is_turn_opening_record(d: &Object, session: &str) -> bool {
    if d.get("type").and_then(Value::as_str) != Some("user")
        || d.get("sessionId").and_then(Value::as_str) != Some(session)
        || d.get("isSidechain").is_some_and(truthy)
        || d.get("isMeta").is_some_and(truthy)
        || d.get("isCompactSummary").is_some_and(truthy)
        || carries_tool_result(d)
    {
        return false;
    }
    let Some(msg) = d.get("message").and_then(Value::as_object) else {
        return false;
    };
    msg.get("role").and_then(Value::as_str) == Some("user")
}

fn carries_tool_result(d: &Object) -> bool {
    d.contains_key("toolUseResult")
        || d.get("message").and_then(|m| m.get("content")).and_then(Value::as_array)
            .is_some_and(|blocks| !blocks.is_empty() && blocks.iter().all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")))
}

/// The turn closing at `Stop`, read once from the hook's own transcript tail (bounded by `punt.prompt_tail_bytes`, through
/// the shared tail cache): the session's last turn-opening prompt record and the session's records after it. The tail is
/// parsed from its end back to that opening record, so a Stop pays for its own turn's records, never the whole window.
pub(crate) struct StopTurn {
    session: String,
    open: Object,
    after: Vec<Object>,
}

fn parse_stop_turn(session: &str, raw: &[u8], truncated: bool) -> Option<StopTurn> {
    let (begin, end) = crate::transcript_tail::complete_line_bounds(raw, truncated);
    let lines_str = std::str::from_utf8(&raw[begin..end]).ok()?;
    let mut after: Vec<Object> = Vec::new();
    for line in lines_str.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            if is_turn_opening_record(&obj, session) {
                after.reverse();
                return Some(StopTurn { session: session.to_owned(), open: obj, after });
            }
            after.push(obj);
        }
    }
    None
}

impl StopTurn {
    /// None when the hook names no session or transcript, the tail does not read, or no opening record is in the window:
    /// every reader takes that as UNKNOWN. Reuses any already-warm tail suffix first, then widens progressively
    /// (`256 KiB -> 1 MiB -> 4 MiB -> limit`) so normal turns never read or pin 8 MiB on cold/trimmed transcripts.
    pub(crate) fn read(hook: &Object, settings: &Settings) -> Option<StopTurn> {
        let field = |k: &str| hook.get(k).and_then(Value::as_str);
        let session = field("session_id").filter(|s| !s.is_empty())?;
        let path_str = field("transcript_path").filter(|p| !p.is_empty())?;
        let limit = settings
            .get("punt.prompt_tail_bytes")
            .or_else(|| crate::facts::catalog_default("punt.prompt_tail_bytes"))
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)))
            .unwrap_or(8 << 20);
        if limit <= 0 {
            return None;
        }
        let path = Path::new(path_str);
        let limit_u64 = limit as u64;
        let mut tried = 0u64;
        if let Some(warm) = crate::transcript_tail::read_warm_suffix(path, settings) {
            let full = warm.as_slice();
            let take = full.len().min(limit_u64 as usize);
            let skip = full.len() - take;
            let raw = &full[skip..];
            let truncated = warm.file_start.saturating_add(skip as u64) > 0;
            if let Some(turn) = parse_stop_turn(session, raw, truncated) {
                return Some(turn);
            }
            if !truncated || take as u64 >= limit_u64 {
                return None;
            }
            tried = take as u64;
        }
        for step in [256 << 10, 1 << 20, 4 << 20, limit_u64] {
            let want = step.min(limit_u64);
            if want <= tried {
                continue;
            }
            let tail = crate::transcript_tail::read_tail(path, want, settings).ok()?;
            if let Some(turn) = parse_stop_turn(session, tail.as_slice(), tail.truncated) {
                return Some(turn);
            }
            if !tail.truncated || want >= limit_u64 {
                return None;
            }
            tried = want;
        }
        None
    }

    /// The opening record's prompt words (`prompt_words`), None when it carries none.
    pub(crate) fn prompt(&self) -> Option<String> {
        prompt_words(self.open.get("message").and_then(Value::as_object).and_then(|m| m.get("content")))
    }

    /// The tool calls the turn's own assistant records made (`tool_use` blocks; a subagent's sidechain is not counted).
    pub(crate) fn tool_calls(&self) -> usize {
        self.after
            .iter()
            .filter(|d| {
                d.get("type").and_then(Value::as_str) == Some("assistant")
                    && d.get("sessionId").and_then(Value::as_str) == Some(self.session.as_str())
                    && !d.get("isSidechain").is_some_and(truthy)
            })
            .filter_map(|d| d.get("message").and_then(|m| m.get("content")).and_then(Value::as_array))
            .flatten()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
            .count()
    }

    /// Whether words proven his stand in the turn (its opening, or typed into it while it ran) and no text the agent wrote
    /// after the last of them is more than `marker`. Words that cannot be proven his say nothing here.
    pub(crate) fn leaves_owner_unanswered(&self, global: &Path, settings: &Settings, marker: &str) -> bool {
        let ledgers = Ledgers::new(global, settings);
        let here = |d: &&Object| d.get("sessionId").and_then(Value::as_str) == Some(self.session.as_str()) && !d.get("isSidechain").is_some_and(truthy);
        let since = match self.after.iter().rposition(|d| here(&d) && ledgers.delivered_owner(d).is_some()) {
            Some(typed) => typed + 1,
            None if ledgers.is_proven_owner(&self.open) => 0,
            None => return false,
        };
        !self.after[since..].iter().filter(here)
            .filter(|d| {
                d.get("type").and_then(Value::as_str) == Some("assistant")
                    && !["isMeta", "isSynthetic", "isCompactSummary", "isApiErrorMessage", "agentId", "agent_id"]
                        .iter()
                        .any(|k| d.get(*k).is_some_and(truthy))
            })
            .filter_map(|d| d.get("message").and_then(Value::as_object))
            .filter(|m| m.get("model").and_then(Value::as_str) != Some("<synthetic>"))
            .filter_map(|m| m.get("content").and_then(Value::as_array))
            .flatten()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::trim))
            .any(|said| !said.is_empty() && said != marker)
    }

    /// Ending a turn requires positive machine evidence, not merely a lack of proof that the owner spoke.
    /// In particular a human delivery can be visible before it has the id and timestamp used for attribution.
    pub(crate) fn restartable(&self, global: &Path, settings: &Settings) -> bool {
        let open = self.opener();
        let machine = injected_prompt(open) || Ledgers::new(global, settings).fleet_typed(
            open.get("message").and_then(|m| m.get("content")), open.get("timestamp"), Some(&self.session),
        ) == Some(true);
        machine && !self.after.iter().any(|row| {
            let Some(att) = row.get("attachment").and_then(Value::as_object) else { return false };
            text(att, "type") == Some("queued_command") && (att.get("humanTurn").is_some_and(truthy) || !injected_prompt(att))
        })
    }

    /// The record that opened the turn closing at Stop. [`StopTurn::read`] passes over the `isMeta` prompt a timer, a wake
    /// or a hook opens a turn with, so `open` may be his message of an earlier turn: the prompt of its own standing after
    /// `open` ([`StopTurn::ends_the_turn`]) is the record the search passed over, and this turn's opener. A record that
    /// carries the turn's own promptId (a skill's body, a compaction's summary) opens nothing, and so does the harness's
    /// end mark, so his own turn keeps `open`.
    fn opener(&self) -> &Object {
        self.after
            .iter()
            .rev()
            .find(|d| {
                self.ends_the_turn(d)
                    && d.get("type").and_then(Value::as_str) == Some("user")
                    && d.get("message").and_then(Value::as_object).and_then(|m| m.get("role")).and_then(Value::as_str) == Some("user")
                    && !carries_tool_result(d)
            })
            .unwrap_or(&self.open)
    }

    /// Whether the turn is owner-present or machine-opened. When `admit_midturn` is true (`away.midturn_owner_present`),
    /// a proven owner `queued_command` attachment delivered inside the turn upgrades a machine-opened turn to `Owner`.
    pub(crate) fn provenance(&self, global: &Path, settings: &Settings, admit_midturn: bool) -> StopTurnProvenance {
        let ledgers = Ledgers::new(global, settings);
        match ledgers.provenance(Some(self.opener())) {
            Provenance::Owner => StopTurnProvenance::Owner,
            Provenance::Unknown => StopTurnProvenance::Unknown,
            Provenance::Machine => {
                let session = Some(self.session.as_str());
                if admit_midturn
                    && self.after.iter().any(|rec| {
                        rec.get("sessionId").and_then(Value::as_str) == session && ledgers.delivered_owner(rec).is_some()
                    })
                {
                    return StopTurnProvenance::Owner;
                }
                StopTurnProvenance::Machine
            }
        }
    }

    /// Whether `d`, written after the opening record, shows that turn over: the harness's end mark, or a prompt that is not
    /// of it. A skill's body or a compaction's summary carries the turn's own promptId and no source; a tool's result opens
    /// nothing and may carry an older id.
    fn ends_the_turn(&self, d: &Object) -> bool {
        if d.get("isSidechain").is_some_and(truthy) {
            return false;
        }
        match text(d, "type") {
            Some("system") => text(d, "subtype") == Some("turn_duration"),
            Some("user") => !carries_tool_result(d)
                && (text(d, "promptId").is_none_or(|id| text(&self.open, "promptId") != Some(id)) || d.get("promptSource").is_some_and(truthy)),
            _ => false,
        }
    }

    pub(crate) fn owner_opened_record_id(&self, global: &Path, settings: &Settings) -> Option<String> {
        if self.after.iter().any(|d| self.ends_the_turn(d)) {
            return None;
        }
        let ledgers = Ledgers::new(global, settings);
        if ledgers.provenance(Some(&self.open)) != Provenance::Owner {
            return None;
        }
        let words = self.prompt()?;
        if mask_pasted(&words).trim_matches(py_space).is_empty() {
            return None;
        }
        let row = ledgers.owner_row(&Value::Object(self.open.clone()))?;
        row.get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ScratchSkipReason {
    /// The record's `workspace`, `cwd`, `project`, or `workspace_roots` lies under a scratch/temp root.
    Workspace,
    /// The transcript file's own path lies under a scratch/temp root outside the estate root.
    Transcript,
    /// A Claude `projects/<encoded>` directory encodes a path under a scratch/temp root.
    EncodedProject,
}

impl ScratchSkipReason {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Workspace => "workspace_under_scratch",
            Self::Transcript => "transcript_under_scratch",
            Self::EncodedProject => "encoded_project_under_scratch",
        }
    }
}

static SCRATCH_SKIP_WORKSPACE: AtomicU64 = AtomicU64::new(0);
static SCRATCH_SKIP_TRANSCRIPT: AtomicU64 = AtomicU64::new(0);
static SCRATCH_SKIP_ENCODED: AtomicU64 = AtomicU64::new(0);

/// Record one prompt passed over because its session ran in a scratch or system temp folder,
/// incrementing the process-wide per-reason counter so no exclusion happens in silence.
pub(crate) fn note_scratch_skip(reason: ScratchSkipReason) {
    let counter = match reason {
        ScratchSkipReason::Workspace => &SCRATCH_SKIP_WORKSPACE,
        ScratchSkipReason::Transcript => &SCRATCH_SKIP_TRANSCRIPT,
        ScratchSkipReason::EncodedProject => &SCRATCH_SKIP_ENCODED,
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// Process-wide counts of prompts passed over for running under a scratch or system temp folder,
/// keyed by reason label.
#[cfg(test)]
pub(crate) fn scratch_skip_counts() -> BTreeMap<&'static str, u64> {
    BTreeMap::from([
        (ScratchSkipReason::Workspace.label(), SCRATCH_SKIP_WORKSPACE.load(Ordering::Relaxed)),
        (ScratchSkipReason::Transcript.label(), SCRATCH_SKIP_TRANSCRIPT.load(Ordering::Relaxed)),
        (ScratchSkipReason::EncodedProject.label(), SCRATCH_SKIP_ENCODED.load(Ordering::Relaxed)),
    ])
}

/// Configured and system scratch/temp roots used to exclude test/scratch sessions across every program
/// (agy `history.jsonl`, Claude transcripts, and prompt-time recording).
#[derive(Clone, Debug)]
struct ScratchRoots {
    /// Normalized (and canonicalized when extant) absolute scratch/temp roots.
    roots: Vec<PathBuf>,
    /// Subset of `roots` that do not contain `global_dir`, so a synthetic test estate rooted under
    /// `std::env::temp_dir()` does not reject its own fake home solely by transcript path prefix while
    /// a real estate under `/home/<user>/.fleet/_global` enforces every root on `transcript_path`.
    transcript_roots: Vec<PathBuf>,
    /// Claude `projects/<encoded>` directory prefixes for every root in `roots`.
    encoded_roots: Vec<String>,
}

fn clean_abs_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(_) => return None,
        }
    }
    (out != Path::new("/")).then_some(out)
}

/// Canonicalize `cleaned` (already an absolute, lexically normalized path); if the leaf no longer
/// exists on disk (e.g. a reaped scratch dir), canonicalize its deepest existing ancestor and
/// re-append the remaining components so symlinks like `/tmp -> /private/tmp` or symlinked links into
/// scratch still resolve.
fn canonicalize_best_effort(cleaned: &Path) -> Option<PathBuf> {
    if let Ok(real) = fs::canonicalize(cleaned) {
        return (real != Path::new("/")).then_some(real);
    }
    let mut tail = Vec::new();
    let mut cur = cleaned;
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else { break };
        cur = parent;
        if let Ok(mut real) = fs::canonicalize(cur) {
            for part in tail.into_iter().rev() {
                real.push(part);
            }
            return (real != Path::new("/")).then_some(real);
        }
    }
    None
}

fn encode_claude_project(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn glob_literal_prefix(pattern: &str) -> Option<PathBuf> {
    let p = Path::new(pattern);
    if !p.is_absolute() {
        return None;
    }
    let mut prefix = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::RootDir => prefix.push(comp.as_os_str()),
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.contains('*') || s.contains('?') || s.contains('[') {
                    break;
                }
                prefix.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir => {
                prefix.pop();
            }
            Component::Prefix(_) => return None,
        }
    }
    clean_abs_path(&prefix)
}

fn setting_text(settings: &Settings, key: &str) -> Option<String> {
    match settings.get(key) {
        Some(v) => v.as_str().map(str::to_owned),
        None => crate::facts::catalog_default(key).and_then(Value::as_str).map(str::to_owned),
    }
}

fn setting_words(settings: &Settings, key: &str) -> Vec<String> {
    let raw = settings.get(key).or_else(|| crate::facts::catalog_default(key));
    raw.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn expand_workspace_template(template: &str, workspace: &str, uid: u32) -> String {
    template
        .replace("{workspace}", workspace.trim_end_matches('/'))
        .replace("{uid}", &uid.to_string())
}

impl ScratchRoots {
    fn from_settings(global: &Path, settings: &Settings) -> Self {
        let mut raw: Vec<PathBuf> = Vec::new();
        let uid = fleetd_infra::peer::effective_uid();
        let workspace = setting_text(settings, "launch.workspace_root")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/work".to_owned());

        if let Some(tpl) = setting_text(settings, "launch.workspace_fab_scratch").filter(|s| !s.trim().is_empty()) {
            let expanded = PathBuf::from(expand_workspace_template(&tpl, &workspace, uid));
            if let Some(parent) = expanded.parent().filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("scratch")) {
                raw.push(parent.to_path_buf());
            }
            raw.push(expanded);
        }
        if let Some(tpl) = setting_text(settings, "launch.workspace_tmpdir").filter(|s| !s.trim().is_empty()) {
            raw.push(PathBuf::from(expand_workspace_template(&tpl, &workspace, uid)));
        }
        if let Some(work_tmp) = setting_text(settings, "ram.work_tmp").filter(|s| !s.trim().is_empty()) {
            raw.push(PathBuf::from(work_tmp));
        }
        for key in ["disk.class.seat_scratch.paths", "disk.class.job_scratch.paths", "disk.class.ram_scratch.paths"] {
            for pattern in setting_words(settings, key) {
                if let Some(prefix) = glob_literal_prefix(&pattern) {
                    raw.push(prefix);
                }
            }
        }
        for env_key in ["FAB_SCRATCH_DIR", "MELD_SCRATCH_DIR", "FLEET_WORK_TMP", "CLAUDE_CODE_TMPDIR", "TMPDIR"] {
            if let Ok(val) = std::env::var(env_key) {
                if !val.trim().is_empty() {
                    raw.push(PathBuf::from(val));
                }
            }
        }
        raw.push(PathBuf::from("/tmp"));
        raw.push(PathBuf::from("/var/tmp"));
        raw.push(std::env::temp_dir());

        let mut root_set = BTreeSet::new();
        for cand in raw {
            if let Some(clean) = clean_abs_path(&cand) {
                if let Some(real) = canonicalize_best_effort(&clean) {
                    root_set.insert(real);
                }
                root_set.insert(clean);
            }
        }
        let roots: Vec<PathBuf> = root_set.into_iter().collect();

        let mut global_variants = Vec::new();
        if let Some(clean) = clean_abs_path(global) {
            if let Some(real) = canonicalize_best_effort(&clean) {
                global_variants.push(real);
            }
            global_variants.push(clean);
        }
        let transcript_roots: Vec<PathBuf> = roots
            .iter()
            .filter(|r| !global_variants.iter().any(|g| g.starts_with(r)))
            .cloned()
            .collect();

        let mut enc_set = BTreeSet::new();
        for r in &roots {
            let enc = encode_claude_project(r);
            if enc.len() > 1 {
                enc_set.insert(enc);
            }
        }
        let encoded_roots: Vec<String> = enc_set.into_iter().collect();
        ScratchRoots { roots, transcript_roots, encoded_roots }
    }

    fn path_under(path: &Path, roots: &[PathBuf]) -> bool {
        let Some(cleaned) = clean_abs_path(path) else { return false };
        if roots.iter().any(|r| cleaned.starts_with(r)) {
            return true;
        }
        canonicalize_best_effort(&cleaned).is_some_and(|real| roots.iter().any(|r| real.starts_with(r)))
    }

    fn encoded_under(&self, encoded: &str) -> bool {
        self.encoded_roots.iter().any(|er| {
            encoded == er || encoded.strip_prefix(er.as_str()).is_some_and(|rest| rest.starts_with('-'))
        })
    }
}

/// Extract Claude's encoded project directory name when `path` sits at `.../projects/<encoded>/<file>`.
fn claude_encoded_project_dir(path: &Path) -> Option<&str> {
    let project_dir = path.parent()?;
    let projects_root = project_dir.parent()?;
    if projects_root.file_name().and_then(|n| n.to_str()) != Some("projects") {
        return None;
    }
    project_dir.file_name().and_then(|n| n.to_str()).filter(|s| !s.is_empty())
}

/// Whether `d` is a structurally valid human prompt or mid-turn `queued_command` candidate (before
/// checking fleet send ledgers), so scratch-folder exclusion counts only candidate prompt lines and
/// never unrelated assistant/sidechain/tool lines.
fn is_human_prompt_candidate(d: &Object) -> bool {
    if d.get("type").and_then(Value::as_str) == Some("attachment") {
        let stamped = ["agentId", "agent_id", "isMeta", "isSynthetic", "isCompactSummary"]
            .iter()
            .any(|k| d.get(*k).is_some_and(truthy));
        if d.get("isSidechain") != Some(&Value::Bool(false)) || stamped {
            return false;
        }
        let Some(att) = d.get("attachment").and_then(Value::as_object) else { return false };
        return att.get("type").and_then(Value::as_str) == Some("queued_command")
            && att.get("commandMode").and_then(Value::as_str) == Some("prompt")
            && att.get("humanTurn") == Some(&Value::Bool(true))
            && att.get("origin") == Some(&serde_json::json!({"kind": "human"}))
            && !att.get("isMeta").is_some_and(truthy)
            && prompt_words(att.get("prompt")).is_some();
    }
    let flags = ["isSidechain", "isMeta", "isCompactSummary", "isSynthetic"];
    let msg = d.get("message").and_then(Value::as_object);
    if flags.iter().any(|k| d.get(*k).is_some_and(|v| !v.is_boolean() || truthy(v)))
        || ["agentId", "agent_id"].iter().any(|k| d.get(*k).is_some_and(truthy))
        || d.get("type").and_then(Value::as_str) != Some("user")
        || d.get("turnOrigin").and_then(Value::as_str) != Some("human")
        || msg.and_then(|m| m.get("role")).and_then(Value::as_str) != Some("user")
        || d.contains_key("toolUseResult")
        || d.get("origin").and_then(Value::as_object).and_then(|o| o.get("kind")).and_then(Value::as_str) != Some("human")
        || text(d, "promptId").is_none()
        || text(d, "sessionId").is_none()
    {
        return false;
    }
    prompt_words(msg.and_then(|m| m.get("content"))).is_some()
}

/// The send records fleet's typing leaves under `<global>/.state`, read strictly: a record that does not read proves
/// nothing, so the words it might explain are UNKNOWN.
pub(crate) struct Ledgers<'a> {
    global: &'a Path,
    settings: &'a Settings,
    // Each send ledger is cached process-wide by file identity (stat stamp) and held as an Arc per reader so
    // repeated hook calls (`PreToolUse`/`Stop`/`UserPromptSubmit`) and backfills clone an Arc instead of
    // re-reading multi-hundred-KiB state files on every call.
    injections: OnceCell<Result<Arc<BTreeSet<String>>, ()>>,
    relays: OnceCell<Result<Arc<Relays>, ()>>,
    sends: OnceCell<Result<Arc<Vec<PaneSend>>, ()>>,
    // Seat registrations can appear inside existing directories between any two calls.
    recipients: OnceCell<BTreeMap<String, String>>,
    scratch_roots: OnceCell<ScratchRoots>,
    scratch_skips: RefCell<BTreeMap<ScratchSkipReason, usize>>,
    unconfirmed: Cell<bool>,
    // The last None came from a send whose words did not read: it will answer the same for ever, unlike a record that
    // does not read.
    blind: Cell<bool>,
}

struct RelayRecord {
    to: Option<String>,
    digest: Option<String>,
    at: Option<f64>,
    unextractable: bool,
}

type Relays = (Vec<RelayRecord>, Vec<(String, f64)>);
/// One pane send (panetyped.py `Ledger`): its at, its recipient, its digest (none when its text did not read), its
/// length in characters (none on a row that names none), and whether it was an argv start (`*/start`, which never sits
/// unsent in an input box).
#[derive(Clone)]
struct PaneSend {
    at: f64,
    to: Option<String>,
    digest: Option<String>,
    chars: Option<usize>,
    from_start: bool,
}

/// Maximum cached entries per ledger type so tests with many temp dirs never leak unbounded RAM.
const LEDGER_CACHE_CAP: usize = 64;
/// Trailing overlap bytes verified before accepting an incremental append to `panetyped.jsonl`.
const PANETYPED_PROBE_BYTES: usize = 64;

struct PaneSendsEntry {
    parsed_end: u64,
    tail_probe: Vec<u8>,
    sends: Arc<Vec<PaneSend>>,
}

struct LedgerCache {
    injections: fleetd_infra::filecache::StatCache<PathBuf, (bool, Arc<BTreeSet<String>>)>,
    relays: fleetd_infra::filecache::StatCache<PathBuf, Arc<Relays>>,
    sends: fleetd_infra::filecache::StatCache<PathBuf, PaneSendsEntry>,
}

impl Default for LedgerCache {
    fn default() -> Self {
        use fleetd_infra::filecache::StatCache;
        Self {
            injections: StatCache::new(LEDGER_CACHE_CAP),
            relays: StatCache::new(LEDGER_CACHE_CAP),
            sends: StatCache::new(LEDGER_CACHE_CAP),
        }
    }
}

impl LedgerCache {
    fn entry_count(&self) -> usize {
        self.injections.len() + self.relays.len() + self.sends.len()
    }

    fn approx_bytes(&self) -> u64 {
        (self.injections.total_bytes() + self.relays.total_bytes() + self.sends.total_bytes()) as u64
    }
}

static LEDGER_CACHE: OnceLock<Mutex<LedgerCache>> = OnceLock::new();

fn ledger_cache() -> &'static Mutex<LedgerCache> {
    LEDGER_CACHE.get_or_init(Default::default)
}

/// Non-blocking heap census reading for `owner_provenance`'s bounded stat-keyed ledger caches.
pub(crate) fn census() -> Vec<Reading> {
    let Some(cache) = LEDGER_CACHE.get() else {
        return Vec::new();
    };
    vec![Reading::new(
        "hooks.owner_provenance.ledgers",
        "settle/owner_provenance.rs:LEDGER_CACHE",
        "LEDGER_CACHE_CAP (64) per-ledger stat-keyed LRU caches",
    )
    .bound(LEDGER_CACHE_CAP * 3)
    .read(cache, |r, held| r.entries(held.entry_count()).bytes(held.approx_bytes()))]
}

fn empty_injections() -> Arc<BTreeSet<String>> {
    static EMPTY: OnceLock<Arc<BTreeSet<String>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(BTreeSet::new())))
}

fn empty_relays() -> Arc<Relays> {
    static EMPTY: OnceLock<Arc<Relays>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new((Vec::new(), Vec::new()))))
}

fn empty_sends() -> Arc<Vec<PaneSend>> {
    static EMPTY: OnceLock<Arc<Vec<PaneSend>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

fn approx_injection_bytes(path: &Path, digests: &BTreeSet<String>) -> usize {
    path.as_os_str().len() + 128 + digests.iter().map(|s| s.len() + 32).sum::<usize>()
}

/// Seed or evict the stat-keyed `resumeturn.json` injection-digest cache immediately after this process atomically
/// rewrites `path` (`replace_atomic` mints a fresh inode).
pub(crate) fn seed_resumeturn_injections(path: &Path, stamp: FileStamp, digests: Option<Arc<BTreeSet<String>>>) {
    let mut held = ledger_cache().lock().unwrap_or_else(|e| e.into_inner());
    match digests {
        Some(digests) => {
            let cost = approx_injection_bytes(path, &digests);
            held.injections.put(path.to_path_buf(), stamp, (true, digests), cost);
        }
        None => {
            held.injections.remove(path);
        }
    }
}

/// Drop `path` from the `resumeturn.json` injection-digest cache (fail-closed on write/stat error).
pub(crate) fn evict_resumeturn_injections(path: &Path) {
    if let Some(cache) = LEDGER_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).injections.remove(path);
    }
}

fn read_strict(path: &Path) -> Result<Option<PyJson>, ()> {
    match read_regular(path) {
        Ok(bytes) => String::from_utf8(bytes).ok().and_then(|t| pyjson::loads_strict(&t)).map(Some).ok_or(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn number(v: Option<&PyJson>) -> Option<f64> {
    match v? {
        PyJson::Int(d) => d.parse().ok(),
        PyJson::Float(f) => Some(*f),
        _ => None,
    }
}

fn object(v: Option<PyJson>) -> Result<Vec<(String, PyJson)>, ()> {
    match v {
        None => Ok(Vec::new()),
        Some(PyJson::Object(pairs)) => Ok(pairs),
        Some(_) => Err(()),
    }
}

fn parse_injections(path: &Path) -> Result<BTreeSet<String>, ()> {
    let typed = |inj: &PyJson| -> Result<String, ()> {
        let t = inj.get("text").and_then(PyJson::as_str).filter(|t| !t.is_empty()).ok_or(())?;
        inj.get("generation").and_then(PyJson::as_str).filter(|g| !g.is_empty()).ok_or(())?;
        let digest = inj.get("digest").and_then(PyJson::as_str).ok_or(())?;
        (digest == sha256_hex(t.as_bytes())).then(|| digest.to_owned()).ok_or(())
    };
    let mut found = BTreeSet::new();
    for (_, entry) in object(read_strict(path)?)? {
        let PyJson::Object(_) = entry else { return Err(()) };
        let history = match entry.get("typed_injections") {
            None => Vec::new(),
            Some(PyJson::Object(pairs)) => pairs.clone(),
            Some(_) => return Err(()),
        };
        for (generation, inj) in &history {
            found.insert(typed(inj)?);
            if inj.get("generation").and_then(PyJson::as_str) != Some(generation.as_str()) {
                return Err(());
            }
        }
        if let Some(inj) = entry.get("injection") {
            found.insert(typed(inj)?);
            let generation = inj.get("generation").and_then(PyJson::as_str);
            if let Some((_, original)) = history.iter().find(|(g, _)| Some(g.as_str()) == generation) {
                let identity = ["generation", "session", "handle", "text", "digest", "adapter", "pids"];
                if identity.iter().any(|k| original.get(k) != inj.get(k)) {
                    return Err(());
                }
            }
        }
    }
    Ok(found)
}

fn parse_relays(path: &Path) -> Result<Relays, ()> {
    let store = object(read_strict(path)?)?;
    let get = |k: &str| store.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
    let raw_records = match get("records") {
        None => Vec::new(),
        Some(PyJson::Array(items)) => items,
        Some(_) => return Err(()),
    };
    let mut records = Vec::with_capacity(raw_records.len());
    for rec in &raw_records {
        let complete = rec.get("via").and_then(PyJson::as_str).is_some_and(|v| !v.is_empty())
            && rec.get("to").is_none_or(|t| t.as_str().is_some())
            && (rec.get("digest").and_then(PyJson::as_str).is_some_and(|d| !d.is_empty())
                || rec.get("unextractable") == Some(&PyJson::Bool(true)));
        if !matches!(rec, PyJson::Object(_)) || !complete {
            return Err(());
        }
        records.push(RelayRecord {
            to: rec.get("to").and_then(PyJson::as_str).map(str::to_owned),
            digest: rec.get("digest").and_then(PyJson::as_str).map(str::to_owned),
            at: number(rec.get("at")),
            unextractable: rec.get("unextractable") == Some(&PyJson::Bool(true)),
        });
    }
    let horizons = object(get("pruned"))?
        .into_iter()
        .map(|(to, at)| number(Some(&at)).map(|at| (to, at)).ok_or(()))
        .collect::<Result<_, _>>()?;
    Ok((records, horizons))
}

fn parse_pane_lines(bytes: &[u8], out: &mut Vec<PaneSend>) -> Result<(), ()> {
    for raw in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let row = std::str::from_utf8(raw).ok().and_then(pyjson::loads).ok_or(())?;
        let at = match row.get("at") {
            Some(PyJson::Str(s)) => s.trim().parse().map_err(|_| ())?,
            other => number(other).ok_or(())?,
        };
        let to = match row.get("to") {
            None | Some(PyJson::Null) => None,
            Some(PyJson::Str(t)) => Some(t.clone()),
            Some(_) => return Err(()),
        };
        let digest = match row.get("digest") {
            None | Some(PyJson::Null) => None,
            Some(PyJson::Str(d)) => Some(d.clone()),
            Some(_) => return Err(()),
        };
        let chars = match row.get("chars") {
            Some(PyJson::Int(n)) => n.parse().ok(),
            _ => None,
        };
        let from_start = row
            .get("via")
            .and_then(PyJson::as_str)
            .is_some_and(|v| v.ends_with("/start"));
        out.push(PaneSend { at, to, digest, chars, from_start });
    }
    Ok(())
}

fn approx_sends_bytes(path: &Path, sends: &[PaneSend]) -> usize {
    let base = path.as_os_str().len() + 128;
    let rows: usize = sends
        .iter()
        .map(|s| 64 + s.to.as_ref().map_or(0, String::len) + s.digest.as_ref().map_or(0, String::len))
        .sum();
    base.saturating_add(rows)
}

enum AppendOutcome {
    Updated(Arc<Vec<PaneSend>>),
    Fallback,
}

fn try_append_sends(
    path: &Path,
    prev_stamp: FileStamp,
    prev_parsed_end: u64,
    prev_probe: &[u8],
    prev_sends: &Arc<Vec<PaneSend>>,
) -> Result<AppendOutcome, ()> {
    let fleetd_infra::filecache::AppendDelta::Delta { buf, probe_len, stamp, settled } =
        fleetd_infra::filecache::read_append_delta(path, prev_stamp, prev_parsed_end, prev_probe).map_err(|_| ())?
    else {
        return Ok(AppendOutcome::Fallback);
    };
    let appended = &buf[probe_len..];
    let delta_end = appended.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
    let (new_sends, new_parsed_end, new_probe) = if delta_end == 0 {
        (Arc::clone(prev_sends), prev_parsed_end, prev_probe.to_vec())
    } else {
        let mut combined = Vec::with_capacity(prev_sends.len() + 8);
        combined.extend_from_slice(prev_sends);
        parse_pane_lines(&appended[..delta_end], &mut combined)?;
        let consumed = probe_len + delta_end;
        let keep = PANETYPED_PROBE_BYTES.min(consumed);
        (Arc::new(combined), prev_parsed_end + delta_end as u64, buf[consumed - keep..consumed].to_vec())
    };
    if settled {
        let approx = approx_sends_bytes(path, &new_sends);
        let mut held = ledger_cache().lock().unwrap_or_else(|e| e.into_inner());
        held.sends.put(
            path.to_path_buf(),
            stamp,
            PaneSendsEntry { parsed_end: new_parsed_end, tail_probe: new_probe, sends: Arc::clone(&new_sends) },
            approx,
        );
    }
    Ok(AppendOutcome::Updated(new_sends))
}

/// Is `at`, when fleet sent something, within `span` seconds before `epoch`, a prompt's own time (unknown: any send is)?
fn near(epoch: Option<f64>, at: Option<f64>, span: f64) -> bool {
    match (epoch, at) {
        (None, _) => true,
        (Some(ts), Some(at)) => at - 1.0 <= ts && ts <= at + span,
        (Some(_), None) => false,
    }
}

/// The digests a pane send of these words can carry: the words whole, and the inner text of one harness paste around them.
fn sent_forms(words: &str) -> Vec<String> {
    std::iter::once(words).chain(paste_inner(words)).map(|w| sha256_hex(folded(w).as_bytes())).collect()
}

impl<'a> Ledgers<'a> {
    pub(crate) fn new(global: &'a Path, settings: &'a Settings) -> Self {
        Ledgers {
            global,
            settings,
            injections: OnceCell::new(),
            relays: OnceCell::new(),
            sends: OnceCell::new(),
            recipients: OnceCell::new(),
            scratch_roots: OnceCell::new(),
            scratch_skips: RefCell::new(BTreeMap::new()),
            unconfirmed: Cell::new(false),
            blind: Cell::new(false),
        }
    }

    fn scratch_roots(&self) -> &ScratchRoots {
        self.scratch_roots.get_or_init(|| ScratchRoots::from_settings(self.global, self.settings))
    }

    pub(crate) fn record_skip(&self, reason: ScratchSkipReason) {
        *self.scratch_skips.borrow_mut().entry(reason).or_insert(0) += 1;
        note_scratch_skip(reason);
    }

    pub(crate) fn skip_counts(&self) -> BTreeMap<ScratchSkipReason, usize> {
        self.scratch_skips.borrow().clone()
    }

    pub(crate) fn scratch_skip_reason(
        &self,
        record: Option<&Object>,
        extra_cwd: Option<&str>,
        transcript_path: Option<&Path>,
    ) -> Option<ScratchSkipReason> {
        let sr = self.scratch_roots();
        let mut explicit_dirs: Vec<&str> = Vec::new();
        if let Some(dir) = extra_cwd.filter(|s| !s.is_empty()) {
            explicit_dirs.push(dir);
        }
        if let Some(d) = record {
            for key in ["workspace", "cwd"] {
                if let Some(dir) = text(d, key) {
                    explicit_dirs.push(dir);
                }
            }
            if let Some(proj) = text(d, "project").filter(|s| s.starts_with('/')) {
                explicit_dirs.push(proj);
            }
            if let Some(arr) = d.get("workspace_roots").and_then(Value::as_array) {
                for item in arr {
                    if let Some(dir) = item.as_str().filter(|s| s.starts_with('/')) {
                        explicit_dirs.push(dir);
                    }
                }
            }
        }
        if let Some(tp) = transcript_path {
            if ScratchRoots::path_under(tp, &sr.transcript_roots) {
                return Some(ScratchSkipReason::Transcript);
            }
            if let Some(encoded) = claude_encoded_project_dir(tp) {
                // For a Claude transcript under `.../projects/<folder>`, decide from that project
                // folder and the transcript path alone — never from the row's live `cwd`, which
                // moves whenever the agent `cd`s into a scratchpad while the owner types. Still
                // honour an explicit non-scratch dir that encodes identically to `<folder>` so
                // hyphenated real folders like `/srv/op/scratch-notes` never false-positive.
                let explained_by_real_dir = explicit_dirs.iter().any(|dir| {
                    !ScratchRoots::path_under(Path::new(dir), &sr.roots)
                        && clean_abs_path(Path::new(dir)).is_some_and(|c| {
                            encode_claude_project(&c) == encoded
                                || canonicalize_best_effort(&c).is_some_and(|r| encode_claude_project(&r) == encoded)
                        })
                });
                return (!explained_by_real_dir && sr.encoded_under(encoded))
                    .then_some(ScratchSkipReason::EncodedProject);
            }
        }
        for dir in &explicit_dirs {
            if ScratchRoots::path_under(Path::new(dir), &sr.roots) {
                return Some(ScratchSkipReason::Workspace);
            }
        }
        None
    }

    fn typed_injections(&self) -> Result<&BTreeSet<String>, ()> {
        self.injections.get_or_init(|| self.read_injections()).as_deref().map_err(|_| ())
    }

    fn read_injections(&self) -> Result<Arc<BTreeSet<String>>, ()> {
        let path = self.global.join(".state/resumeturn.json");
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).injections.remove(&path);
                return Ok(empty_injections());
            }
            _ => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).injections.remove(&path);
                return Err(());
            }
        };
        let (stamp, cacheable) = fleetd_infra::filecache::meta_stamp(&meta);
        if let Some((_, val)) = ledger_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .injections
            .get_if(&path, |s, (self_written, _)| *s == stamp && (*self_written || cacheable))
        {
            return Ok(Arc::clone(val));
        }
        let parsed = match parse_injections(&path) {
            Ok(set) => Arc::new(set),
            Err(()) => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).injections.remove(&path);
                return Err(());
            }
        };
        if cacheable && FileStamp::of_file(&path) == Some(stamp) {
            let cost = approx_injection_bytes(&path, &parsed);
            ledger_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .injections
                .put(path, stamp, (false, Arc::clone(&parsed)), cost);
        }
        Ok(parsed)
    }

    fn relays(&self) -> Result<&Relays, ()> {
        self.relays.get_or_init(|| self.read_relays()).as_deref().map_err(|_| ())
    }

    fn read_relays(&self) -> Result<Arc<Relays>, ()> {
        let path = self.global.join(".state/relaytexts.json");
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).relays.remove(&path);
                return Ok(empty_relays());
            }
            _ => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).relays.remove(&path);
                return Err(());
            }
        };
        let (stamp, cacheable) = fleetd_infra::filecache::meta_stamp(&meta);
        if cacheable {
            if let Some(val) = ledger_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .relays
                .get_matching(&path, &stamp)
            {
                return Ok(Arc::clone(val));
            }
        }
        let parsed = match parse_relays(&path) {
            Ok(relays) => Arc::new(relays),
            Err(()) => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).relays.remove(&path);
                return Err(());
            }
        };
        if cacheable && FileStamp::of_file(&path) == Some(stamp) {
            let approx = path.as_os_str().len()
                + 128
                + parsed
                    .0
                    .iter()
                    .map(|r| 64 + r.to.as_ref().map_or(0, String::len) + r.digest.as_ref().map_or(0, String::len))
                    .sum::<usize>()
                + parsed.1.iter().map(|(k, _)| k.len() + 32).sum::<usize>();
            ledger_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .relays
                .put(path, stamp, Arc::clone(&parsed), approx);
        }
        Ok(parsed)
    }

    /// panetyped.py `Ledger`: each send's (at, to, digest), a send whose text did not read carrying none. A line that does
    /// not read is the whole record's UNKNOWN; a line still being written waits for its newline.
    fn pane_sends(&self) -> Result<&Vec<PaneSend>, ()> {
        self.sends.get_or_init(|| self.read_sends()).as_deref().map_err(|_| ())
    }

    fn read_sends(&self) -> Result<Arc<Vec<PaneSend>>, ()> {
        let path = fleetd_infra::panetyped::path(self.global);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).sends.remove(&path);
                return Ok(empty_sends());
            }
            _ => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).sends.remove(&path);
                return Err(());
            }
        };
        let (stamp, cacheable) = fleetd_infra::filecache::meta_stamp(&meta);
        let append_candidate = {
            let mut held = ledger_cache().lock().unwrap_or_else(|e| e.into_inner());
            if cacheable {
                if let Some(e) = held.sends.get_matching(&path, &stamp) {
                    return Ok(Arc::clone(&e.sends));
                }
            }
            match held.sends.get_entry(&path) {
                Some((&prev_stamp, e))
                    if prev_stamp.dev == stamp.dev
                        && prev_stamp.ino == stamp.ino
                        && stamp.len > prev_stamp.len
                        && e.parsed_end <= stamp.len =>
                {
                    Some((prev_stamp, e.parsed_end, e.tail_probe.clone(), Arc::clone(&e.sends)))
                }
                Some(_) => {
                    held.sends.remove(&path);
                    None
                }
                None => None,
            }
        };
        if let Some((prev_stamp, prev_end, prev_probe, prev_sends)) = append_candidate {
            match try_append_sends(&path, prev_stamp, prev_end, &prev_probe, &prev_sends) {
                Ok(AppendOutcome::Updated(sends)) => return Ok(sends),
                Ok(AppendOutcome::Fallback) => {
                    ledger_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .sends
                        .retain(|p, s, _| p != &path || *s != prev_stamp);
                }
                Err(()) => {
                    ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).sends.remove(&path);
                    return Err(());
                }
            }
        }
        let bytes = match read_regular(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).sends.remove(&path);
                return Ok(empty_sends());
            }
            Err(_) => {
                ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).sends.remove(&path);
                return Err(());
            }
        };
        let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
        let mut out = Vec::new();
        if parse_pane_lines(&bytes[..end], &mut out).is_err() {
            ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).sends.remove(&path);
            return Err(());
        }
        let parsed = Arc::new(out);
        if cacheable && FileStamp::of_file(&path) == Some(stamp) {
            let keep = PANETYPED_PROBE_BYTES.min(end);
            let tail_probe = bytes[end - keep..end].to_vec();
            let approx = approx_sends_bytes(&path, &parsed);
            ledger_cache().lock().unwrap_or_else(|e| e.into_inner()).sends.put(
                path,
                stamp,
                PaneSendsEntry { parsed_end: end as u64, tail_probe, sends: Arc::clone(&parsed) },
                approx,
            );
        }
        Ok(parsed)
    }

    fn recipients(&self) -> &BTreeMap<String, String> {
        self.recipients.get_or_init(|| {
            let mut out = BTreeMap::new();
            let mut prev_handles: Vec<(String, String)> = Vec::new();
            let dirs = |p: &Path| -> Vec<std::fs::DirEntry> {
                let mut v: Vec<_> = std::fs::read_dir(p).map(|d| d.flatten().collect()).unwrap_or_default();
                v.sort_by_key(std::fs::DirEntry::file_name);
                v.into_iter().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).collect()
            };
            for family in dirs(&self.global.join("seats")) {
                let mut found = vec![(family.file_name(), family.path().join("register.json"))];
                found.extend(dirs(&family.path()).into_iter().map(|c| (c.file_name(), c.path().join("register.json"))));
                for (name, path) in found {
                    let Ok(bytes) = read_regular(&path) else { continue };
                    let Ok(Value::Object(d)) = serde_json::from_slice::<Value>(&bytes) else { continue };
                    let Some(session) = text(&d, "session").map(str::to_owned) else { continue };
                    out.insert(session.clone(), session.clone());
                    for key in ["handle", "seat", "identity"] {
                        if let Some(v) = text(&d, key) {
                            out.insert(v.to_owned(), session.clone());
                        }
                    }
                    let name = name.to_string_lossy().into_owned();
                    if !name.is_empty() {
                        out.entry(name).or_insert(session);
                    }
                }
            }
            // Live front seat records: `<global>/fleetd-front/seats/<seat>.json`.
            let mut front_files: Vec<PathBuf> = std::fs::read_dir(self.global.join("fleetd-front/seats"))
                .map(|d| d.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            front_files.sort();
            for path in front_files {
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Ok(bytes) = read_regular(&path) else { continue };
                let Ok(Value::Object(d)) = serde_json::from_slice::<Value>(&bytes) else { continue };
                let session = text(&d, "session").map(str::to_owned);
                let session_prev = text(&d, "session_prev").map(str::to_owned);
                if let Some(sess) = session.as_ref() {
                    out.insert(sess.clone(), sess.clone());
                    for key in ["handle", "pane_key", "seat", "identity"] {
                        if let Some(v) = text(&d, key) {
                            out.insert(v.to_owned(), sess.clone());
                        }
                    }
                    if let Some(h) = d
                        .get("antigravity_launch")
                        .and_then(Value::as_object)
                        .and_then(|a| text(a, "handle"))
                    {
                        out.insert(h.to_owned(), sess.clone());
                    }
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()) {
                        out.entry(stem.to_owned()).or_insert_with(|| sess.clone());
                    }
                }
                if let Some(hp) = text(&d, "handle_prev").map(str::to_owned) {
                    if let Some(prev_sess) = text(&d, "handle_prev_session")
                        .map(str::to_owned)
                        .or_else(|| session_prev.clone())
                        .or(session)
                    {
                        prev_handles.push((hp, prev_sess));
                    }
                }
                if let Some(ps) = session_prev {
                    out.entry(ps.clone()).or_insert(ps);
                }
            }
            for (hp, prev_sess) in prev_handles {
                out.entry(hp).or_insert(prev_sess);
            }
            out
        })
    }

    fn applies(&self, to: Option<&str>, session: Option<&str>) -> bool {
        let (Some(session), Some(to)) = (session.filter(|s| !s.is_empty()), to.filter(|t| !t.is_empty())) else { return true };
        let known = self.recipients();
        to == session || known.get(to).map(String::as_str) == Some(session) || !known.contains_key(to)
    }

    /// `_fleet_typed` over one line read off a vendor surface that keeps no owner provenance stamp (OpenCode's session
    /// context): Some(true) fleet typed it (an upkeep opener, a panetyped send, a typed injection or a relay),
    /// Some(false) nothing fleet sent explains it, None UNKNOWN (a record that does not read). The caller treats
    /// None as fleet's (fail closed): unproven words are never promoted to his.
    pub(crate) fn fleet_typed_words(&self, text: &str, at: Option<&str>, session: Option<&str>) -> Option<bool> {
        let content = Value::String(text.to_string());
        let ts = at.map(|t| Value::String(t.to_string()));
        self.fleet_typed(Some(&content), ts.as_ref(), session)
    }

    /// Whether fleet's own send ledgers (`resumeturn.json`, `relaytexts.json`, `panetyped.jsonl`) explain the WHOLE
    /// `words`: `Some(true)` yes, `Some(false)` no, `None` a ledger or window setting did not read.
    fn whole_prompt_sent(&self, words: &str, epoch: Option<f64>, session: Option<&str>) -> Option<bool> {
        let digests = [sha256_hex(words.as_bytes()), sha256_hex(folded(words).as_bytes())];
        if self.typed_injections().ok()?.iter().any(|d| digests.contains(d)) {
            return Some(true);
        }
        let relay_window = RELAY_WINDOW_S;
        let (records, _) = self.relays().ok()?;
        let relayed = records.iter().filter(|r| !r.unextractable).any(|r| {
            r.digest.as_deref().is_some_and(|d| digests.iter().any(|x| x == d))
                && self.applies(r.to.as_deref(), session)
                && near(epoch, r.at, relay_window)
        });
        if relayed {
            return Some(true);
        }
        if self.sent(words, epoch, session).ok()? {
            return Some(true);
        }
        Some(false)
    }

    fn fleet_typed(&self, content: Option<&Value>, ts: Option<&Value>, session: Option<&str>) -> Option<bool> {
        let words = prompt_words(content)?;
        if machine_words(&words) || upkeep_prompt(&words, self.settings) {
            return Some(true);
        }
        let epoch = ts.and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64);
        if self.whole_prompt_sent(&words, epoch, session)? {
            return Some(true);
        }
        let relay_window = RELAY_WINDOW_S;
        let (records, horizons) = self.relays().ok()?;
        let typed_window = TYPED_WINDOW_S;
        let sends = self.pane_sends().ok()?;
        let reaches = |to: &Option<String>| self.applies(to.as_deref(), session);
        let blind = typed_window.min(relay_window);
        if epoch.is_some() && sends.iter().any(|s| s.digest.is_none() && near(epoch, Some(s.at), blind) && reaches(&s.to)) {
            self.blind.set(true);
            return None;
        }
        let Some(ts) = epoch else { return Some(false) };
        let tomb = horizons.iter().any(|(to, at)| ts <= at + relay_window && self.applies(Some(to), session))
            || records.iter().any(|r| {
                r.unextractable
                    && r.at.is_some()
                    && near(epoch, r.at, relay_window)
                    && self.applies(r.to.as_deref(), session)
            });
        (!tomb).then_some(false)
    }

    /// panetyped.py `typed`: did fleet send these words into `session` within `punt.typed_window_s` before `epoch`: the words
    /// whole and, inside one harness paste envelope, its inner text. Err: the typed record or its window does not read.
    ///
    /// A row whose pane no register resolves reaches every session ([`Ledgers::applies`]): it explains the same words
    /// for the relay's window only, so one `continue` sent to no settled pane does not make the owner's own `continue`
    /// unproven for an hour in every pane. A row of a pane a register resolves reaches that pane alone and keeps the
    /// whole window.
    fn sent(&self, words: &str, epoch: Option<f64>, session: Option<&str>) -> Result<bool, ()> {
        let window = TYPED_WINDOW_S;
        let anywhere = RELAY_WINDOW_S.min(window);
        let forms = sent_forms(words);
        Ok(self.pane_sends()?.iter().any(|s| {
            if !s.digest.as_ref().is_some_and(|d| forms.contains(d)) || !near(epoch, Some(s.at), window) {
                return false;
            }
            let one_pane = s.to.as_deref().is_some_and(|to| self.recipients().contains_key(to));
            near(epoch, Some(s.at), if one_pane { window } else { anywhere }) && self.applies(s.to.as_deref(), session)
        }))
    }

    /// [`Ledgers::sent`] for the power-compact carry, which reads a whole transcript: `digests` is this record's own
    /// ([`Ledgers::sent_digests`]), so only words fleet ever sent ask when and into which session. A record that does not
    /// read, or words with no time, prove nothing, and the words stay his.
    pub(crate) fn sent_words(&self, digests: &BTreeSet<String>, words: &str, at: &str, session: Option<&str>) -> bool {
        let Some(epoch) = UtcTimestamp::parse_iso_utc(at).map(UtcTimestamp::as_unix_f64) else { return false };
        sent_forms(words).iter().any(|d| digests.contains(d)) && self.sent(words, Some(epoch), session).unwrap_or(false)
    }

    /// The digest of every pane send whose text read; empty when the record does not read.
    pub(crate) fn sent_digests(&self) -> BTreeSet<String> {
        self.pane_sends().map_or_else(|_| BTreeSet::new(), |sends| sends.iter().filter_map(|s| s.digest.clone()).collect())
    }

    fn after_typed(&self, words: &str, ts: Option<&Value>, session: Option<&str>) -> Option<String> {
        let window = TYPED_WINDOW_S;
        let anywhere = RELAY_WINDOW_S.min(window);
        let epoch = ts.and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64);
        if self.whole_prompt_sent(words, epoch, session) != Some(false) {
            return None;
        }
        let cuts: Vec<usize> = words.char_indices().map(|(i, _)| i).collect();
        let cut = self
            .pane_sends()
            .ok()?
            .iter()
            .filter(|s| {
                if s.from_start {
                    return false;
                }
                let one_pane = s.to.as_deref().is_some_and(|to| self.recipients().contains_key(to));
                let span = if one_pane { window } else { anywhere };
                near(epoch, Some(s.at), span) && self.applies(s.to.as_deref(), session)
            })
            .filter_map(|s| {
                let cut = *cuts.get(s.chars?)?;
                (cut > 0 && s.digest.as_deref() == Some(sha256_hex(folded(&words[..cut]).as_bytes()).as_str())).then_some(cut)
            })
            .max()?;
        let rest = words[cut..].trim_matches(py_space);
        (!rest.is_empty()).then(|| rest.to_owned())
    }

    /// The prompt record `d` with its words cut to what follows a line fleet typed ([`Ledgers::after_typed`]), when that
    /// remainder reads as the owner's own by the same provenance every prompt is read by; else None.
    fn owner_after_typed(&self, d: &Object) -> Option<Object> {
        let words = prompt_words(d.get("message").and_then(Value::as_object).and_then(|m| m.get("content")))?;
        let rest = self.after_typed(&words, d.get("timestamp"), text(d, "sessionId"))?;
        let mut shaped = d.clone();
        shaped.get_mut("message")?.as_object_mut()?.insert("content".into(), Value::String(rest));
        (self.provenance(Some(&shaped)) == Provenance::Owner).then_some(shaped)
    }

    pub(crate) fn human_user_record(&self, d: &Object) -> bool {
        let flags = ["isSidechain", "isMeta", "isCompactSummary", "isSynthetic"];
        let msg = d.get("message").and_then(Value::as_object);
        let refused = flags.iter().any(|k| d.get(*k).is_some_and(|v| !v.is_boolean() || truthy(v)))
            || ["agentId", "agent_id"].iter().any(|k| d.get(*k).is_some_and(truthy))
            || d.get("type").and_then(Value::as_str) != Some("user")
            || msg.and_then(|m| m.get("role")).and_then(Value::as_str) != Some("user")
            || d.contains_key("toolUseResult")
            || d.get("origin").and_then(Value::as_object).and_then(|o| o.get("kind")).and_then(Value::as_str) != Some("human")
            || text(d, "promptId").is_none()
            || text(d, "sessionId").is_none();
        if refused {
            return false;
        }
        let content = msg.and_then(|m| m.get("content"));
        if let Some(Value::Array(blocks)) = content {
            if !blocks.is_empty() && blocks.iter().all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")) {
                return false;
            }
        }
        match self.fleet_typed(content, d.get("timestamp"), text(d, "sessionId")) {
            Some(typed) => !typed && !injected_prompt(d),
            None => {
                self.unconfirmed.set(true);
                false
            }
        }
    }

    /// punt.py `record_provenance` over `owner_prompt_identity` (:117): OWNER only for turnOrigin human, a native pane arrival and a
    /// human user record fleet did not type.
    fn provenance(&self, record: Option<&Object>) -> Provenance {
        let Some(d) = record else { return Provenance::Unknown };
        let owner = d.get("turnOrigin").and_then(Value::as_str) == Some("human") && pane_prompt(d) && self.human_user_record(d);
        if owner { Provenance::Owner } else { Provenance::Machine }
    }

    /// punt.py `record_provenance(record) == OWNER`, reused by `ownerask.prompt_lines`.
    pub(crate) fn is_proven_owner(&self, record: &Object) -> bool {
        self.provenance(Some(record)) == Provenance::Owner
    }

    pub(crate) fn delivered_owner(&self, d: &Object) -> Option<String> {
        let session = d.get("sessionId").cloned().unwrap_or(Value::Null);
        let stamped = ["agentId", "agent_id", "isMeta", "isSynthetic", "isCompactSummary"].iter().any(|k| d.get(*k).is_some_and(truthy));
        if d.get("type").and_then(Value::as_str) != Some("attachment") || d.get("isSidechain") != Some(&Value::Bool(false)) || stamped {
            return None;
        }
        let att = d.get("attachment").and_then(Value::as_object)?;
        let human = att.get("origin") == Some(&serde_json::json!({"kind": "human"}));
        if att.get("type").and_then(Value::as_str) != Some("queued_command")
            || att.get("commandMode").and_then(Value::as_str) != Some("prompt")
            || att.get("humanTurn") != Some(&Value::Bool(true))
            || !human
            || att.get("isMeta").is_some_and(truthy)
        {
            return None;
        }
        let ident = att.get("delivery_id").filter(|v| truthy(v)).or_else(|| d.get("uuid")).and_then(Value::as_str).filter(|i| !i.is_empty())?;
        let stamp = att.get("timestamp").filter(|v| truthy(v)).or_else(|| d.get("timestamp")).and_then(Value::as_str)?;
        let shaped = serde_json::json!({"type": "user", "isSidechain": false, "sessionId": session, "promptId": ident,
                                        "uuid": d.get("uuid"), "timestamp": stamp, "origin": {"kind": "human"},
                                        "promptSource": "queued", "turnOrigin": "human",
                                        "message": {"role": "user", "content": att.get("prompt")}});
        let Value::Object(shaped) = shaped else { return None };
        (self.provenance(Some(&shaped)) == Provenance::Owner).then(|| ident.to_owned())
    }

    #[allow(dead_code)]
    pub(crate) fn backfill_row(&self, record: &Value) -> Result<Option<Object>, ()> {
        self.backfill_row_at(record, None)
    }

    /// [`Ledgers::backfill_row`] with the transcript's own path so sessions under a scratch or temp folder
    /// (by `cwd`/`workspace`/`project`, transcript path, or Claude encoded project dir) are excluded and
    /// counted with their reason.
    pub(crate) fn backfill_row_at(&self, record: &Value, transcript_path: Option<&Path>) -> Result<Option<Object>, ()> {
        self.unconfirmed.set(false);
        self.blind.set(false);
        if let Some(d) = record.as_object() {
            if is_human_prompt_candidate(d) {
                if let Some(reason) = self.scratch_skip_reason(Some(d), None, transcript_path) {
                    self.record_skip(reason);
                    return Ok(None);
                }
            }
        }
        let row = self.owner_row(record);
        // A prompt in a blind send's window is not proven his and never will be: it is passed over, not asked again.
        if self.unconfirmed.get() && !self.blind.get() { Err(()) } else { Ok(row) }
    }

    /// One row of agy's own list of the prompts typed into its box (`history.jsonl`: `display`, `timestamp` in ms,
    /// `conversationId`) as a record row, or None: a slash or shell command (it has a `type`), a row with no conversation,
    /// a session under a scratch or temp folder, or words fleet typed there. Err: the typed record does not read, so the row is asked again. agy's transcript stamps
    /// no human origin (a scripted `-p` prompt reads like a typed one). The list says what stood in the box, never who typed it,
    /// so the row is context and proves nothing (`fleetd_infra::ownerwords::attributed`).
    pub(crate) fn agy_typed_row_at(&self, record: &Value, transcript_path: Option<&Path>) -> Result<Option<Object>, ()> {
        let text = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("");
        let (words, conversation) = (text("display"), text("conversationId"));
        let Some(ms) = record.get("timestamp").and_then(Value::as_u64) else { return Ok(None) };
        if words.trim().is_empty() || conversation.is_empty() || record.get("type").is_some_and(truthy) {
            return Ok(None);
        }
        if let Some(reason) = self.scratch_skip_reason(record.as_object(), None, transcript_path) {
            self.record_skip(reason);
            return Ok(None);
        }
        let at = format!("{}.{:03}Z", &fleetd_infra::time::epoch_ts((ms / 1000) as i64)[..19], ms % 1000);
        if self.fleet_typed_words(words, Some(&at), Some(conversation)).ok_or(())? {
            return Ok(None);
        }
        let shaped = serde_json::json!({"uuid": format!("{}{conversation}-{ms}", fleetd_infra::ownerwords::LISTED_ID), "timestamp": at, "sessionId": conversation,
                                        "message": {"content": words}});
        Ok(shaped.as_object().and_then(|d| row_of(d, None, self.settings)))
    }

    fn owner_row(&self, record: &Value) -> Option<Object> {
        let d = record.as_object()?;
        if d.get("type").and_then(Value::as_str) != Some("attachment") {
            if self.provenance(Some(d)) == Provenance::Owner {
                return row_of(d, None, self.settings);
            }
            if self.unconfirmed.get() {
                return None;
            }
            return row_of(&self.owner_after_typed(d)?, None, self.settings);
        }
        // A message he typed while a turn ran, after a line fleet typed into the same box, is his from where the line ends.
        let cut;
        let (d, ident) = match self.delivered_owner(d) {
            Some(ident) => (d, ident),
            None => {
                if self.unconfirmed.get() {
                    return None;
                }
                let att = d.get("attachment").and_then(Value::as_object)?;
                let words = prompt_words(att.get("prompt"))?;
                let at = att.get("timestamp").filter(|v| truthy(v)).or_else(|| d.get("timestamp"));
                let rest = self.after_typed(&words, at, text(d, "sessionId"))?;
                let mut shaped = d.clone();
                shaped.get_mut("attachment")?.as_object_mut()?.insert("prompt".into(), Value::String(rest));
                cut = shaped;
                (&cut, self.delivered_owner(&cut)?)
            }
        };
        let att = d.get("attachment").and_then(Value::as_object)?;
        // The attachment's words, stamp and id onto row_of's fields: its id is the delivery's, its at the queue time.
        let at = att.get("timestamp").filter(|v| truthy(v)).or_else(|| d.get("timestamp")).cloned().unwrap_or(Value::Null);
        let shaped = serde_json::json!({"uuid": ident, "timestamp": at, "sessionId": d.get("sessionId"),
                                        "message": {"content": att.get("prompt")}});
        row_of(shaped.as_object()?, None, self.settings)
    }
}

fn row_of(record: &Object, seat: Option<&str>, settings: &Settings) -> Option<Object> {
    let words = match record.get("message").and_then(Value::as_object).and_then(|m| m.get("content")) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .map(|b| b.get("text").filter(|t| truthy(t)).map(py_str).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    if words.trim_matches(py_space).is_empty() {
        return None;
    }
    let or = |a: &str, b: &str| record.get(a).filter(|v| truthy(v)).or_else(|| record.get(b).filter(|v| truthy(v))).map(py_str).unwrap_or_default();
    let field = |k: &str| record.get(k).filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    let mut row = Object::new();
    row.insert("id".into(), Value::String(or("uuid", "promptId")));
    row.insert("at".into(), Value::String(field("timestamp")));
    row.insert("session".into(), Value::String(field("sessionId")));
    row.insert("text".into(), Value::String(words.clone()));
    row.insert("seat".into(), seat.map_or(Value::Null, |s| Value::String(s.to_owned())));
    row.extend(speaker_fields(&words, settings));
    Some(row)
}

fn speaker_fields(words: &str, settings: &Settings) -> Object {
    let table: BTreeSet<String> = settings
        .get("prompt.speakers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(py_str(e).split('|').next()?.trim_matches(py_space).trim_matches(['{', '}']).to_lowercase()))
        .filter(|t| !t.is_empty())
        .collect();
    let mut out = Object::new();
    if table.is_empty() {
        return out;
    }
    let mut segs: Vec<(String, &str)> = Vec::new();
    if fleet_nudge(words) {
        segs.push(("fleet".into(), "injection"));
    } else {
        let default = settings.get("prompt.default_speaker").map(py_str).unwrap_or_default();
        let default = default.trim_matches(['{', '}', ' ']).to_lowercase();
        let seen = mask_pasted(words);
        let mut cuts = Vec::new();
        let mut prev: Option<char> = None;
        for (i, c) in seen.char_indices() {
            if c == '{' && prev.is_none_or(py_space) {
                let rest = &seen[i + 1..];
                let len = rest.find('}').unwrap_or(0);
                let tag = &rest[..len];
                let valid = tag.starts_with(|c: char| c.is_ascii_alphabetic()) && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                if valid && table.contains(&tag.to_lowercase()) {
                    cuts.push((i, tag.to_lowercase()));
                }
            }
            prev = Some(c);
        }
        let head = cuts.first().map_or(seen.as_str(), |(at, _)| &seen[..*at]);
        if (!head.trim_matches(py_space).is_empty() || cuts.is_empty()) && !default.is_empty() {
            segs.push((default, "default"));
        }
        for (_, tag) in cuts {
            if segs.last().is_none_or(|(t, by)| *t != tag || *by != "tag") {
                segs.push((tag, "tag"));
            }
        }
    }
    let field = |pick: fn(&(String, &str)) -> Value| match segs.len() {
        1 => pick(&segs[0]),
        _ => Value::Array(segs.iter().map(pick).collect()),
    };
    if !segs.is_empty() {
        out.insert("speaker".into(), field(|s| Value::String(s.0.clone())));
        out.insert("speaker_by".into(), field(|s| Value::String(s.1.to_owned())));
    }
    out
}

/// ownerwords.py `_PASTED`: each `<pasted_content ...>...</pasted_content ...>` (to the end when unclosed) masked to spaces,
/// one per character, so a tag inside a paste opens nothing.
pub(crate) fn mask_pasted(words: &str) -> String {
    let mut out = String::with_capacity(words.len());
    let mut rest = words;
    while let Some(at) = rest.find("<pasted_content") {
        let after = &rest[at + "<pasted_content".len()..];
        if after.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
            out.push_str(&rest[..at + "<pasted_content".len()]);
            rest = after;
            continue;
        }
        let Some(open) = after.find('>') else { break };
        let body = &after[open + 1..];
        let end = body.find("</pasted_content").and_then(|c| {
            let close = &body[c + "</pasted_content".len()..];
            (!close.starts_with(|ch: char| ch.is_alphanumeric() || ch == '_')).then_some(c + "</pasted_content".len())
                .and_then(|from| body[from..].find('>').map(|g| from + g + 1))
        });
        let whole = "<pasted_content".len() + open + 1 + end.unwrap_or(body.len());
        out.push_str(&rest[..at]);
        out.extend(rest[at..at + whole].chars().map(|_| ' '));
        rest = &rest[at + whole..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod first_turn_tests {
    use super::*;

    fn composed(template: &str, seat: &str) -> String {
        folded(&template.replace("{seat}", seat).replace("{purpose}", "Hold the fold.").replace("{tree}", "").replace("{held}", "2").replace("{width}", "4"))
    }

    #[test]
    fn a_start_first_turn_is_fleets_from_its_template_and_nothing_else_is() {
        for (_, shipped) in fleetd_seats::duty::FIRST_TURN_LINES {
            assert_eq!(fleetd_infra::programtext::typed_part(&composed(shipped, "seat-a")), None, "the record's proof knows the shipped first turn");
        }
        let none = Settings::new();
        for (_, template) in fleetd_seats::duty::FIRST_TURN_LINES {
            let line = composed(template, "demo-expert");
            assert!(upkeep_prompt(&line, &none), "{line}");
            assert!(upkeep_prompt(&format!("{line}\n\nSTANDING GRANTS: x"), &none), "a card after it");
            assert!(upkeep_prompt(&format!("[from fleet] {line}"), &none), "a poster label before it");
            assert!(!upkeep_prompt(&format!("he wrote: {line}"), &none), "quoted inside his words");
        }
        assert!(!upkeep_prompt("restart the seat after a restart of your process", &none));
        assert!(!upkeep_prompt("You are starting fresh as seat ", &none), "a seat name is one word, never empty");
        let boot = fleetd_seats::panewake_watches::boot_line("fleet-worker-2");
        assert!(upkeep_prompt(&boot, &none), "the boot watch's typed line is fleet's: {boot}");
        assert!(upkeep_prompt(&format!("[from fleet] {boot}"), &none), "a poster label before it");
        assert!(!upkeep_prompt(&format!("he wrote: {boot}"), &none), "quoted inside his words");
        // A configured template is the one recognised; a lead too short to be a mark recognises nothing.
        let mut set = Settings::new();
        set.insert("fleet_wake.first_turn_line".into(), Value::from("Hello again {seat}, the pass restarted you. {purpose}"));
        set.insert("fleet_wake.spawn_first_turn_line".into(), Value::from("{purpose} hi"));
        assert!(upkeep_prompt("Hello again neon, the pass restarted you. Hold the fold.", &set));
        assert!(!upkeep_prompt(&composed(fleetd_seats::duty::RESTART_FIRST_TURN_DEFAULT, "x"), &set), "the default no longer runs");
        assert!(!upkeep_prompt("Hold the fold. hi", &set));
    }
}

#[cfg(test)]
mod ledger_cache_tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_global(tag: &str) -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-owner-prov-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".state")).unwrap();
        dir
    }

    fn thread_rchar() -> u64 {
        fleetd_infra::proc::thread_read_bytes().expect("read /proc/thread-self/io rchar")
    }

    #[test]
    fn recipients_see_registration_in_existing_large_family_on_next_read() {
        let global = temp_global("new-recipient");
        let family = global.join("seats/family");
        for n in 0..40 {
            fs::create_dir_all(family.join(format!("seat-{n}"))).unwrap();
        }
        let settings = Settings::new();
        let first = Ledgers::new(&global, &settings);
        assert!(first.recipients().is_empty());
        fs::write(family.join("seat-1/register.json"), br#"{"session":"fresh","seat":"new-seat"}"#).unwrap();
        let next = Ledgers::new(&global, &settings);
        assert_eq!(next.recipients().get("new-seat").map(String::as_str), Some("fresh"));
        assert!(next.applies(Some("new-seat"), Some("fresh")));
        assert!(!next.applies(Some("new-seat"), Some("other")));
        fs::remove_dir_all(global).unwrap();
    }

    #[test]
    fn ledgers_cache_cuts_rchar_and_invalidates_on_mutate_append_truncate_and_register_edit() {
        let global = temp_global("rchar-and-invalidation");
        let state = global.join(".state");

        // 1. ~400 KiB resumeturn.json
        let mut resume_root = Map::new();
        for i in 0..160usize {
            let text = format!("resume-inj-{i:04}-{}", "a".repeat(2300));
            let digest = sha256_hex(text.as_bytes());
            resume_root.insert(
                format!("seat-{i:03}"),
                serde_json::json!({
                    "typed_injections": {
                        format!("gen-{i}"): {
                            "generation": format!("gen-{i}"),
                            "text": text,
                            "digest": digest,
                        }
                    }
                }),
            );
        }
        let resume_path = state.join("resumeturn.json");
        fs::write(&resume_path, serde_json::to_vec(&Value::Object(resume_root.clone())).unwrap()).unwrap();

        // 2. ~360 KiB relaytexts.json (recipient lookup is lazy on digest match)
        let mut relay_records = Vec::with_capacity(200);
        for i in 0..200usize {
            relay_records.push(serde_json::json!({
                "via": "relay",
                "to": "other-seat",
                "digest": sha256_hex(format!("relay-msg-{i}").as_bytes()),
                "at": 1_700_000_000.0 + i as f64,
                "pad": "b".repeat(1650),
            }));
        }
        let relay_path = state.join("relaytexts.json");
        let mut relay_doc = serde_json::json!({
            "records": relay_records,
            "pruned": {"other-seat": 1_600_000_000.0},
        });
        fs::write(&relay_path, serde_json::to_vec(&relay_doc).unwrap()).unwrap();

        // 3. ~440 KiB panetyped.jsonl
        let pane_path = fleetd_infra::panetyped::path(&global);
        let mut pane_buf = String::with_capacity(460_000);
        for i in 0..220usize {
            let line = serde_json::json!({
                "at": 1_700_000_000.0 + i as f64,
                "chars": 16,
                "digest": sha256_hex(format!("pane-send-{i}").as_bytes()),
                "to": "other-seat",
                "via": "tmux",
                "pad": "c".repeat(1850),
            });
            pane_buf.push_str(&line.to_string());
            pane_buf.push('\n');
        }
        fs::write(&pane_path, pane_buf.as_bytes()).unwrap();

        // 4. Seat registers under <global>/seats/<family>/<seat>/register.json
        for i in 0..10usize {
            let sdir = global.join(format!("seats/fam-{i}/seat-{i}"));
            fs::create_dir_all(&sdir).unwrap();
            fs::write(
                sdir.join("register.json"),
                serde_json::json!({
                    "session": format!("sess-other-{i}"),
                    "seat": format!("other-seat-{i}"),
                    "handle": format!("h-{i}"),
                })
                .to_string(),
            )
            .unwrap();
        }
        let target_reg_dir = global.join("seats/fam-target/target-seat");
        fs::create_dir_all(&target_reg_dir).unwrap();
        let target_reg = target_reg_dir.join("register.json");
        fs::write(
            &target_reg,
            serde_json::json!({"session": "sess-other-mapped", "seat": "alias-seat", "handle": "h-target"}).to_string(),
        )
        .unwrap();

        let settings = Settings::new();

        let owner_prompt = Value::String("genuine owner prompt not sent by fleet".into());
        let ts_val = Value::String("2026-12-14T18:00:00Z".into());
        let ts_epoch = UtcTimestamp::parse_iso_utc("2026-12-14T18:00:00Z").unwrap().as_unix_f64();

        // Large documents must not enter the stamp cache during the same racy-write window
        // as small ones. Start the cold/warm measurement on a stable fixture.
        let recent = Ledgers::new(&global, &settings);
        assert_eq!(recent.pane_sends().unwrap().len(), 220);
        if !FileStamp::from_meta(&fs::metadata(&pane_path).unwrap()).settled() {
            let held = ledger_cache().lock().unwrap_or_else(|e| e.into_inner());
            assert!(held.sends.get_entry(&pane_path).is_none());
        }
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        // Cold fill (1 call)
        let r_cold_0 = thread_rchar();
        let t_cold_0 = Instant::now();
        let cold_ans = Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target"));
        let cold_ms = t_cold_0.elapsed().as_secs_f64() * 1000.0;
        let cold_rchar = thread_rchar().saturating_sub(r_cold_0);
        assert_eq!(cold_ans, Some(false), "genuine prompt must read as not fleet-typed");
        assert!(cold_rchar >= 1_000_000, "cold fill must read >= 1 MiB of ledgers, got {cold_rchar}");

        // 20 warm calls
        let r_warm_0 = thread_rchar();
        let t_warm_0 = Instant::now();
        for _ in 0..20 {
            let ans = Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target"));
            assert_eq!(ans, Some(false));
        }
        let warm_total_ms = t_warm_0.elapsed().as_secs_f64() * 1000.0;
        let warm_avg_ms = warm_total_ms / 20.0;
        let warm_total_rchar = thread_rchar().saturating_sub(r_warm_0);
        let warm_per_call = warm_total_rchar / 20;
        eprintln!(
            "AB_OWNER_PROV_LEDGER_CACHE: cold_rchar={cold_rchar}B ({cold_ms:.2}ms) warm_20_rchar={warm_total_rchar}B ({warm_per_call}B/call, {warm_avg_ms:.3}ms/call)"
        );
        // Cold-vs-warm per-call rchar must drop by >15x (total across 20 warm calls < cold_rchar).
        assert!(
            warm_total_rchar * 15 < cold_rchar * 20 && warm_per_call < cold_rchar / 15,
            "expected >15x rchar reduction: cold={cold_rchar}B/call warm={warm_per_call}B/call (20-call total={warm_total_rchar}B)"
        );

        // Heap census must register the bounded ledger cache with live entries and byte accounting.
        let ledger_reading = crate::census_row::of("hooks.owner_provenance.ledgers", crate::heap_census);
        assert!(ledger_reading.entries >= 3, "expected live ledger cache entries: {ledger_reading:?}");
        assert!(ledger_reading.bytes.is_some_and(|b| b > 0) && ledger_reading.bound.is_some(), "expected bounded byte accounting: {ledger_reading:?}");

        drop(_clk); // Later writes must be fresh, not three seconds old.
        // Mutation 1: atomic replacement of resumeturn.json invalidates immediately.
        let inj_prompt = "newly injected resume prompt text";
        let inj_digest = sha256_hex(inj_prompt.as_bytes());
        resume_root.insert(
            "seat-new".into(),
            serde_json::json!({
                "typed_injections": {
                    "gen-new": {"generation": "gen-new", "text": inj_prompt, "digest": inj_digest}
                }
            }),
        );
        fleetd_infra::fs::replace_atomic(
            &resume_path,
            &serde_json::to_vec(&Value::Object(resume_root.clone())).unwrap(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .unwrap();
        assert_eq!(
            Ledgers::new(&global, &settings).fleet_typed(Some(&Value::String(inj_prompt.into())), Some(&ts_val), Some("sess-target")),
            Some(true),
            "atomic replace of resumeturn.json must invalidate immediately"
        );

        // Mutation 2: rewrite of relaytexts.json invalidates immediately.
        let relay_prompt = "newly relayed machine text";
        let relay_digest = sha256_hex(relay_prompt.as_bytes());
        relay_doc["records"].as_array_mut().unwrap().push(serde_json::json!({
            "via": "relay",
            "to": "sess-target",
            "digest": relay_digest,
            "at": ts_epoch - 5.0,
        }));
        fs::write(&relay_path, serde_json::to_vec(&relay_doc).unwrap()).unwrap();
        assert_eq!(
            Ledgers::new(&global, &settings).fleet_typed(Some(&Value::String(relay_prompt.into())), Some(&ts_val), Some("sess-target")),
            Some(true),
            "rewrite of relaytexts.json must invalidate immediately"
        );

        // Mutation 3: append to panetyped.jsonl invalidates immediately AND reads only the delta (< 16 KiB).
        let pane_prompt = "freshly pane typed line";
        let pane_digest = sha256_hex(folded(pane_prompt).as_bytes());
        {
            let mut f = OpenOptions::new().append(true).open(&pane_path).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "at": ts_epoch - 3.0,
                    "chars": pane_prompt.chars().count(),
                    "digest": pane_digest,
                    "to": "alias-seat",
                    "via": "tmux",
                })
            )
            .unwrap();
            f.flush().unwrap();
        }
        // Currently alias-seat maps to sess-other-mapped (not sess-target), so it does NOT apply to sess-target yet.
        // Isolate the append read from the just-rewritten injection and relay documents, which
        // must still be reread until settled. Keep the end-to-end classification assertion below.
        let ledgers = Ledgers::new(&global, &settings);
        ledgers.typed_injections().unwrap();
        ledgers.relays().unwrap();
        let r_inc_0 = thread_rchar();
        let ans_other = ledgers.fleet_typed(
            Some(&Value::String(pane_prompt.into())),
            Some(&ts_val),
            Some("sess-target"),
        );
        let inc_rchar = thread_rchar().saturating_sub(r_inc_0);
        assert_eq!(ans_other, Some(false), "send to alias-seat (mapped to sess-other-mapped) must not apply to sess-target");
        eprintln!("AB_OWNER_PROV_PANETYPED_APPEND: delta_rchar={inc_rchar}B (file ~440 KiB)");
        assert!(
            inc_rchar < 16 * 1024,
            "panetyped.jsonl append should incrementally read < 16 KiB, read {inc_rchar}B"
        );

        // Mutation 4: in-place mutation of register.json twice in the same millisecond immediately updates recipients().
        fs::write(
            &target_reg,
            serde_json::json!({"session": "sess-target", "seat": "alias-seat", "handle": "h-target"}).to_string(),
        )
        .unwrap();
        assert_eq!(
            Ledgers::new(&global, &settings).fleet_typed(
                Some(&Value::String(pane_prompt.into())),
                Some(&ts_val),
                Some("sess-target"),
            ),
            Some(true),
            "in-place edit of register.json must immediately map alias-seat -> sess-target"
        );
        // Second immediate in-place edit (exact same byte length as the first!)
        fs::write(
            &target_reg,
            serde_json::json!({"session": "sess-other2", "seat": "alias-seat", "handle": "h-target"}).to_string(),
        )
        .unwrap();
        assert_eq!(
            Ledgers::new(&global, &settings).fleet_typed(
                Some(&Value::String(pane_prompt.into())),
                Some(&ts_val),
                Some("sess-target"),
            ),
            Some(false),
            "second same-length in-place edit of register.json must immediately invalidate"
        );

        // Mutation 5: truncation/rewrite of panetyped.jsonl removing the appended send falls back cleanly.
        fs::write(&pane_path, pane_buf.as_bytes()).unwrap();
        assert_eq!(
            Ledgers::new(&global, &settings).fleet_typed(
                Some(&Value::String(pane_prompt.into())),
                Some(&ts_val),
                Some("sess-other-mapped"),
            ),
            Some(false),
            "truncating panetyped.jsonl must immediately invalidate cached sends"
        );

        // Mutation 6: fail-closed on corrupt resumeturn.json (never caches errors) and recovers on restore.
        fs::write(&resume_path, b"{corrupt json").unwrap();
        assert_eq!(
            Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target")),
            None,
            "corrupt resumeturn.json must fail closed as UNKNOWN (None)"
        );
        fs::write(&resume_path, serde_json::to_vec(&Value::Object(resume_root)).unwrap()).unwrap();
        assert_eq!(
            Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target")),
            Some(false),
            "restoring valid resumeturn.json must immediately recover"
        );

        // Mutation 7: symlink fails closed (never follows symlinks).
        let link_target = state.join("real_resume.json");
        fs::write(&link_target, b"{}").unwrap();
        fs::remove_file(&resume_path).unwrap();
        std::os::unix::fs::symlink(&link_target, &resume_path).unwrap();
        assert_eq!(
            Ledgers::new(&global, &settings).fleet_typed(Some(&owner_prompt), Some(&ts_val), Some("sess-target")),
            None,
            "symlink resumeturn.json must fail closed as UNKNOWN (None)"
        );

        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn turn_door_short_circuits_non_command_prompts_without_reading_ledgers() {
        let global = temp_global("turn-door-short-circuit");
        let state = global.join(".state");
        let chat = global.join("chat");
        fs::create_dir_all(&chat).unwrap();

        // Populate a cold ~400 KiB resumeturn.json that would be read if turn_door ran provenance first.
        let mut resume_root = Map::new();
        for i in 0..160usize {
            let text = format!("td-inj-{i:04}-{}", "z".repeat(2300));
            let digest = sha256_hex(text.as_bytes());
            resume_root.insert(
                format!("seat-{i:03}"),
                serde_json::json!({
                    "typed_injections": {
                        format!("gen-{i}"): {"generation": format!("gen-{i}"), "text": text, "digest": digest}
                    }
                }),
            );
        }
        fs::write(
            state.join("resumeturn.json"),
            serde_json::to_vec(&Value::Object(resume_root)).unwrap(),
        )
        .unwrap();

        let session = "td-short-sess";
        let transcript = global.join(format!("{session}.jsonl"));
        let non_cmd = serde_json::json!({
            "type": "user",
            "isSidechain": false,
            "sessionId": session,
            "promptId": "pid-plain",
            "uuid": "u-plain",
            "timestamp": "2026-12-14T18:00:00Z",
            "origin": {"kind": "human"},
            "promptSource": "typed",
            "turnOrigin": "human",
            "message": {"role": "user", "content": "just a normal coding prompt"},
        });
        let away_cmd = serde_json::json!({
            "type": "user",
            "isSidechain": false,
            "sessionId": session,
            "promptId": "pid-away",
            "uuid": "u-away",
            "timestamp": "2026-12-14T18:00:01Z",
            "origin": {"kind": "human"},
            "promptSource": "typed",
            "turnOrigin": "human",
            "message": {"role": "user", "content": "/away stepping out"},
        });
        fs::write(&transcript, format!("{non_cmd}\n{away_cmd}\n")).unwrap();

        let env = BTreeMap::from([
            ("FLEET_CHAT_NAME".to_string(), "test-seat".to_string()),
            ("FLEET_CHAT_ROOM".to_string(), "main".to_string()),
        ]);
        let settings = Settings::new();
        let make_payload = |pid: &str| {
            let Value::Object(m) = serde_json::json!({
                "hook_event_name": "PreToolUse",
                "session_id": session,
                "prompt_id": pid,
                "transcript_path": transcript.to_string_lossy(),
            }) else {
                unreachable!()
            };
            m
        };

        // Non-command prompt must short-circuit BEFORE reading the cold 400 KiB resumeturn.json.
        let r0 = thread_rchar();
        let none_eff = super::super::turn_door::effect(&global, &make_payload("pid-plain"), &chat, &env, &settings);
        let non_cmd_rchar = thread_rchar().saturating_sub(r0);
        assert!(none_eff.is_none(), "normal prompt must emit no turn_door effect");
        assert!(
            non_cmd_rchar < 16 * 1024,
            "non-command PreToolUse read {non_cmd_rchar}B (must not read cold 400 KiB resumeturn.json)"
        );

        // Actual `/away` command must still run provenance and emit the turn_door effect.
        let away_eff = super::super::turn_door::effect(&global, &make_payload("pid-away"), &chat, &env, &settings);
        assert!(away_eff.is_some(), "owner /away prompt must still emit turn_door effect");

        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn scratch_skip_reason_enforces_component_boundaries_symlinks_and_claude_encoded_dirs() {
        let global = temp_global("scratch-boundaries");
        let real_dir = global.join("real-workspace");
        let link_to_tmp = real_dir.join("link-into-tmp");
        let tmp_target = std::env::temp_dir().join(format!("g5-ow-symlink-target-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_target);
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&tmp_target).unwrap();
        std::os::unix::fs::symlink(&tmp_target, &link_to_tmp).unwrap();

        let mut settings = Settings::new();
        settings.insert("launch.workspace_fab_scratch".into(), Value::from("/srv/op/scratch"));
        settings.insert("ram.work_tmp".into(), Value::from("/work/tmp"));
        let ledgers = Ledgers::new(&global, &settings);

        for ok in ["/srv/op/scratchpad", "/srv/op/scratch-notes", "/tmp2/real", "/tmp/x/../../srv/op/dev"] {
            assert_eq!(ledgers.scratch_skip_reason(None, Some(ok), None), None, "must keep {ok}");
        }
        let link_child = link_to_tmp.join("missing-sub").to_string_lossy().into_owned();
        for bad in ["/srv/op/scratch", "/srv/op/scratch/sub", "/work/tmp/fleetrt-live", "/srv/op/dev/../../../tmp/run", &link_child] {
            assert_eq!(ledgers.scratch_skip_reason(None, Some(bad), None), Some(ScratchSkipReason::Workspace), "must reject {bad}");
        }
        assert_eq!(
            ledgers.scratch_skip_reason(None, None, Some(Path::new("/home/op/.claude/projects/-tmp-probe/s.jsonl"))),
            Some(ScratchSkipReason::EncodedProject)
        );
        assert_eq!(ledgers.scratch_skip_reason(None, None, Some(Path::new("/home/op/.claude/projects/-srv-op-scratchpad/s.jsonl"))), None);
        assert_eq!(
            ledgers.scratch_skip_reason(None, Some("/srv/op/scratch-notes"), Some(Path::new("/home/op/.claude/projects/-srv-op-scratch-notes/s.jsonl"))),
            None
        );
        // Real Claude project folder whose agent cd'd into scratch keeps owner words; scratch project folder skips even with real cwd.
        let rec_scratch_cwd = serde_json::json!({"cwd": "/srv/op/scratch/run-1"});
        assert_eq!(
            ledgers.scratch_skip_reason(rec_scratch_cwd.as_object(), Some("/srv/op/scratch/run-1"), Some(Path::new("/home/op/.claude/projects/-srv-op-workspace-app/s.jsonl"))),
            None
        );
        let rec_real_cwd = serde_json::json!({"cwd": "/srv/op/workspace/app"});
        assert_eq!(
            ledgers.scratch_skip_reason(rec_real_cwd.as_object(), Some("/srv/op/workspace/app"), Some(Path::new("/home/op/.claude/projects/-srv-op-scratch-run-1/s.jsonl"))),
            Some(ScratchSkipReason::EncodedProject)
        );
        let before = scratch_skip_counts()["workspace_under_scratch"];
        ledgers.record_skip(ScratchSkipReason::Workspace);
        assert!(scratch_skip_counts()["workspace_under_scratch"] > before);

        let _ = fs::remove_dir_all(&tmp_target);
        let _ = fs::remove_dir_all(&global);
    }
}
