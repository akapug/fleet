//! Seat memory, idle-seat, rest-live & reserve-park passes.

#![forbid(unsafe_code)]

use super::{clock_day_hm, compact_text, format_span, parse_ts_epoch};
use fleetd_infra::time::pk_span;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

// ============================================================================
// 3. Seat Memory (`seatmem.py`)
// ============================================================================

pub const SEAT_MEM_CEILING_KEY: &str = "seats.memory_ceiling_mb";

#[derive(Clone, Debug, Default)]
pub struct SeatMemState {
    pub seats: BTreeMap<String, (f64, Value)>,
    /// (the pass's time, {seat: {kb, ceiling_kb, why}}) of the seats the last pass read at or over their ceiling.
    pub now: Option<(f64, BTreeMap<String, Value>)>,
}

impl SeatMemState {
    /// The memory bound's last pass: the seats it read at or over their ceiling and why each was not relaunched.
    pub fn set_now(&mut self, at: f64, seats: BTreeMap<String, Value>) {
        self.now = Some((at, seats));
    }

    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        self.seats.insert(seat.to_string(), (ev_at, data.clone()));
    }

    pub fn query(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "seat-memory: {} seat(s) asked, recycled or held for passing their family's ceiling ({SEAT_MEM_CEILING_KEY})",
            self.seats.len()
        )];
        let mb = |v: Option<i64>| v.map_or_else(|| "?".into(), |kb| (kb / 1024).to_string());
        // A Devin seat is bounded in its conversation's message nodes, every other in memory.
        let sizes = |d: &Value| {
            let n = |key: &str| d.get(key).and_then(Value::as_i64);
            match (n("nodes"), n("ceiling_nodes")) {
                (Some(nodes), limit) => format!("{nodes} message nodes over {}", limit.map_or_else(|| "?".into(), |l| l.to_string())),
                _ => format!("{} MB over {} MB", mb(n("kb")), mb(n("ceiling_kb"))),
            }
        };
        for (seat, (at, d)) in &self.seats {
            let action = d.get("action").and_then(Value::as_str).unwrap_or("");
            let pid = d.get("pid").and_then(Value::as_i64).map_or_else(|| "?".into(), |p| p.to_string());
            if action == "recycled" {
                let new_pid = d.get("new_pid").and_then(Value::as_i64).map_or_else(|| "?".into(), |p| p.to_string());
                lines.push(format!(
                    "  {seat:<26} recycled {}: pid {pid} {} MB -> pid {new_pid} {} MB, listener {}",
                    clock_day_hm(*at),
                    mb(d.get("before_kb").and_then(Value::as_i64)),
                    mb(d.get("after_kb").and_then(Value::as_i64)),
                    d.get("listener").and_then(Value::as_str).unwrap_or("UNKNOWN")
                ));
            } else {
                lines.push(format!(
                    "  {seat:<26} {action} {}: pid {pid} at {}: {}",
                    clock_day_hm(*at),
                    sizes(d),
                    d.get("said").and_then(Value::as_str).unwrap_or("")
                ));
            }
        }
        if let Some((at, seats)) = &self.now {
            for (seat, d) in seats {
                lines.push(format!(
                    "  {seat:<26} now {}: {}: {}",
                    clock_day_hm(*at),
                    sizes(d),
                    d.get("why").and_then(Value::as_str).unwrap_or("")
                ));
            }
        }
        lines
    }
}

// ============================================================================
// 6. Idle Seat & Reader (`idleseat.py` + `idleseatread.py`)
// ============================================================================

pub const IDLE_SEAT_PREFIX: &str = "idle-seat/";
pub const IDLE_SEAT_CAP_PREFIX: &str = "idle-seat-cap/";

trait RowFields {
    fn field(&self, key: &str) -> Option<&Value>;
}

impl RowFields for Value {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
}

impl RowFields for Map<String, Value> {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
}

fn canonical_seat<'a>(name: &'a str, seat_aliases: &'a BTreeMap<String, String>) -> &'a str {
    if seat_aliases.is_empty() {
        return name;
    }
    seat_aliases
        .get(&name.to_lowercase())
        .map(String::as_str)
        .unwrap_or(name)
}

/// Whether two seat names are one seat today: equal, or each the same current name under the rename lineage (`seat_aliases` is [`fleetd_seats::record::current_names`]).
pub fn same_seat(a: &str, b: &str, seat_aliases: &BTreeMap<String, String>) -> bool {
    a.eq_ignore_ascii_case(b)
        || canonical_seat(a, seat_aliases).eq_ignore_ascii_case(canonical_seat(b, seat_aliases))
}

pub fn awaiting_close_confirmation(
    row: &Map<String, Value>,
    seat: &str,
    seat_aliases: &BTreeMap<String, String>,
    project_matches: impl FnMut(&str) -> bool,
    is_project_lead: impl Fn(&str) -> bool,
) -> bool {
    awaiting_close_fields_with(row, seat, seat_aliases, project_matches, &is_project_lead)
}

fn awaiting_close_fields_with(
    row: &impl RowFields,
    seat: &str,
    seat_aliases: &BTreeMap<String, String>,
    mut project_matches: impl FnMut(&str) -> bool,
    is_project_lead: &impl Fn(&str) -> bool,
) -> bool {
    let Some(proposal) = row.field("close_proposal") else {
        return false;
    };
    let proposal_matches = proposal["project"]
        .as_str()
        .is_some_and(&mut project_matches)
        && proposal["by"]
            .as_str()
            .is_some_and(|by| same_seat(by, seat, seat_aliases));
    if !proposal_matches {
        return false;
    }
    let bounded = proposal.get("hold_until").and_then(Value::as_f64);
    if bounded.is_some_and(|until| fleetd_infra::time::unix_now_ns().is_some_and(|ns| ns as f64 / 1e9 >= until)) {
        return false;
    }
    match row.field("ev").and_then(Value::as_str) {
        Some("close_proposal") => row
            .field("by")
            .and_then(Value::as_str)
            .is_some_and(|by| same_seat(by, seat, seat_aliases)),
        Some("observed") => {
            // Machine trunk proof (`observed.rank == "measured"`) stamps top-level `ev` and `by`
            // without retiring an open close proposal. CLI observations (`rank == "told"`) and unranked
            // observations still supersede it.
            let Some(observed) = row.field("observed").and_then(Value::as_object) else {
                return false;
            };
            if let (Some(row_by), Some(obs_by)) = (
                row.field("by").and_then(Value::as_str),
                observed.get("by").and_then(Value::as_str),
            ) {
                if !row_by.eq_ignore_ascii_case(obs_by) {
                    return false;
                }
            }
            let at = |v: Option<&Value>| v.and_then(parse_ts_epoch);
            let before = at(proposal.get("at")).zip(at(observed.get("ts"))).is_some_and(|(prop, obs)| obs < prop);
            observed.get("rank").and_then(Value::as_str) == Some("measured")
                && !before
                && unanswered(row, proposal, seat, seat_aliases, is_project_lead)
        }
        Some("comment") => bounded.is_some() && unanswered(row, proposal, seat, seat_aliases, is_project_lead),
        Some("handoff") => {
            bounded.is_some()
                && row.field("by").and_then(Value::as_str) == Some(MACHINE_SENDER)
                && unanswered(row, proposal, seat, seat_aliases, is_project_lead)
        }
        _ => false,
    }
}

/// The name the resident's own passes write under (fleetd-tasks `SENDER`).
const MACHINE_SENDER: &str = "fleetd";

const COMMENT_MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];

fn strip_leading_markup(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_whitespace() || COMMENT_MARKUP.contains(&c))
}

fn is_hex_sha_token(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| matches!(c, ':' | ',' | ';' | '.' | '(' | ')' | '[' | ']' | '`'));
    let t = t.strip_prefix("commit:").unwrap_or(t);
    (6..=40).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit())
}

fn starts_with_word_ci<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    let bytes = s.as_bytes();
    let w = word.as_bytes();
    if bytes.len() < w.len() || !bytes[..w.len()].eq_ignore_ascii_case(w) {
        return None;
    }
    let rest = &s[w.len()..];
    if rest.as_bytes().first().is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') {
        return None;
    }
    Some(rest)
}

fn is_non_answer_comment(text: &str) -> bool {
    let first_line = text
        .lines()
        .map(strip_leading_markup)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first_line.is_empty() {
        return true;
    }
    if let Some(rest) = starts_with_word_ci(first_line, "read") {
        let after_read = rest.trim_start();
        let next_tok = after_read.split_whitespace().next().unwrap_or("");
        if is_hex_sha_token(next_tok)
            || (rest.starts_with('-')
                && (starts_with_word_ci(&rest[1..], "ok").is_some()
                    || starts_with_word_ci(&rest[1..], "fault").is_some()))
            || starts_with_word_ci(after_read, "clean").is_some()
        {
            return true;
        }
    }
    if let Some(rest) = starts_with_word_ci(first_line, "seen") {
        let after = rest.trim_start_matches(COMMENT_MARKUP);
        let after_ws = after.trim_start();
        let in_part = starts_with_word_ci(after_ws, "in")
            .and_then(|r| starts_with_word_ci(r.trim_start(), "part"))
            .is_some();
        if !in_part
            && (after.is_empty()
                || after.starts_with([':', ',', '('])
                || (after.starts_with(char::is_whitespace)
                    && after_ws.starts_with(|c: char| c.is_alphanumeric())))
        {
            return true;
        }
    }
    if starts_with_word_ci(first_line, "landed").is_some() {
        return true;
    }
    if starts_with_word_ci(first_line, "part").is_some() {
        let tokens: Vec<&str> = first_line.split_whitespace().take(12).collect();
        if tokens.iter().any(|t| {
            t.trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .eq_ignore_ascii_case("landed")
        }) {
            return true;
        }
    }
    if starts_with_word_ci(first_line, "lead").is_none() {
        let tokens: Vec<&str> = first_line.split_whitespace().take(10).collect();
        if tokens.windows(2).any(|w| {
            w[0].trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .eq_ignore_ascii_case("landed")
                && is_hex_sha_token(w[1])
        }) {
            return true;
        }
    }
    false
}

fn says_yes_or_no_to_close(text: &str) -> bool {
    const YES_NO_STANDALONE: &[&str] = &[
        "yes", "no", "not yet", "confirmed", "approved", "agreed", "lgtm", "rejected", "declined", "denied", "nack",
    ];
    const CLOSE_PHRASES: &[&str] = &[
        "not closed",
        "not closing",
        "not ended",
        "not done",
        "not met",
        "not seen",
        "seen in part",
        "close not taken",
        "close rejected",
        "close declined",
        "close refused",
        "close denied",
        "do not close",
        "don't close",
        "cannot close",
        "can't close",
        "won't close",
        "hold close",
        "keep open",
        "keep it open",
        "kept open",
        "stay open",
        "stays open",
        "reopen",
        "reopened",
        "wrong end",
        "still broken",
        "no to close",
        "no to the close",
        "yes to close",
        "yes to the close",
        "confirm close",
        "confirm the close",
        "close confirmed",
        "approve close",
        "approve the close",
        "close approved",
        "agree to close",
        "ok to close",
        "good to close",
        "ready to close",
        "close it",
        "end it",
        "end the row",
        "ship it",
    ];
    let matches_clause = |clause: &str| -> bool {
        let s = strip_leading_markup(clause);
        if s.is_empty() {
            return false;
        }
        for w in YES_NO_STANDALONE {
            if let Some(rest) = starts_with_word_ci(s, w) {
                let tail = rest.trim_start_matches(|c: char| c.is_whitespace() || COMMENT_MARKUP.contains(&c));
                if tail.is_empty() || tail.starts_with([':', ',', ';', '.', '!', '-', '—']) {
                    return true;
                }
            }
        }
        CLOSE_PHRASES.iter().any(|phrase| starts_with_word_ci(s, phrase).is_some())
    };
    for line in text.lines() {
        let trimmed = strip_leading_markup(line);
        if trimmed.is_empty() {
            continue;
        }
        if matches_clause(trimmed) {
            return true;
        }
        for sep in [": ", ". "] {
            if let Some((head, tail)) = trimmed.split_once(sep) {
                if head.len() <= 80 && matches_clause(tail) {
                    return true;
                }
            }
        }
    }
    false
}

fn row_is_project_lead(
    row: &impl RowFields,
    by: &str,
    seat_aliases: Option<&BTreeMap<String, String>>,
    is_project_lead: &impl Fn(&str) -> bool,
) -> bool {
    let by = by.trim();
    if by.is_empty() {
        return false;
    }
    if row
        .field("lead")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|lead| match seat_aliases {
            Some(aliases) => same_seat(by, lead, aliases),
            None => by.eq_ignore_ascii_case(lead),
        })
    {
        return true;
    }
    is_project_lead(by)
}

fn comment_answers_close_proposal(comment: &Value, is_project_lead: impl Fn(&str) -> bool) -> bool {
    let text = comment.get("text").and_then(Value::as_str).unwrap_or("");
    if is_non_answer_comment(text) {
        return false;
    }
    let by = comment.get("by").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if !by.is_empty() && is_project_lead(by) {
        return true;
    }
    says_yes_or_no_to_close(text)
}

fn unanswered(
    row: &impl RowFields,
    proposal: &Value,
    seat: &str,
    seat_aliases: &BTreeMap<String, String>,
    is_project_lead: &impl Fn(&str) -> bool,
) -> bool {
    let bounded = proposal.get("hold_until").is_some_and(Value::is_number);
    let proposed = proposal.get("at").and_then(parse_ts_epoch);
    let since = |at: Option<&Value>| match (proposed, at.and_then(parse_ts_epoch)) {
        (Some(prop), Some(at)) => at > prop,
        _ => bounded,
    };
    let told = row.field("observed").and_then(Value::as_object).is_some_and(|o| {
        o.get("rank").and_then(Value::as_str) != Some("measured") && since(o.get("ts"))
    });
    let answered = row.field("comments").and_then(Value::as_array).into_iter().flatten().any(|c| {
        since(c.get("at").or_else(|| c.get("ts")))
            && !(bounded && c.get("by").and_then(Value::as_str).is_some_and(|by| same_seat(by, seat, seat_aliases)))
            && comment_answers_close_proposal(c, |by| row_is_project_lead(row, by, Some(seat_aliases), is_project_lead))
    });
    !told && !answered
}

/// Whether `row` carries a close proposal that still STANDS: its `close_proposal` field is set, its `hold_until` (when it
/// has one) has not lapsed, and nobody has answered it since — no answering comment (from the project lead, or saying
/// yes/no to the close in words; never a `READ <sha>` line, a landing line, or `SEEN`), no handoff, and no observation
/// short of a machine's after the proposal's own `at`.
fn close_proposal_active(
    row: &Map<String, Value>,
    hold_until_now: Option<f64>,
    seat_aliases: Option<&BTreeMap<String, String>>,
    is_project_lead: impl Fn(&str) -> bool,
) -> bool {
    let Some(proposal) = row.get("close_proposal").filter(|p| p.is_object()) else {
        return false;
    };
    let bounded = proposal.get("hold_until").and_then(Value::as_f64);
    if let Some(now) = hold_until_now {
        if bounded.is_some_and(|until| now >= until) {
            return false;
        }
    }
    let proposer = proposal.get("by").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let proposed = proposal.get("at").and_then(parse_ts_epoch);
    let since = |at: Option<&Value>| match (proposed, at.and_then(parse_ts_epoch)) {
        (Some(prop), Some(at)) => at > prop,
        // No readable order of the acts proves nothing: only a dated answer answers.
        _ => false,
    };
    let same = |a: &str, b: &str| match seat_aliases {
        Some(aliases) => same_seat(a, b, aliases),
        None => a.eq_ignore_ascii_case(b),
    };
    let told = row.get("observed").and_then(Value::as_object).is_some_and(|o| {
        o.get("rank").and_then(Value::as_str) != Some("measured") && since(o.get("ts"))
    });
    let answered = row.get("comments").and_then(Value::as_array).into_iter().flatten().any(|c| {
        since(c.get("at").or_else(|| c.get("ts")))
            && !(bounded.is_some()
                && proposer.is_some_and(|p| {
                    c.get("by").and_then(Value::as_str).is_some_and(|by| same(by.trim(), p))
                }))
            && comment_answers_close_proposal(c, |by| row_is_project_lead(row, by, seat_aliases, &is_project_lead))
    });
    let ev = row.get("ev").and_then(Value::as_str);
    let handed = ev == Some("handoff")
        && since(row.get("at"))
        && (hold_until_now.is_some()
            || !row.get("by").and_then(Value::as_str).is_some_and(|by| {
                let by = by.trim();
                let owner = row.get("owner").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
                by == MACHINE_SENDER
                    || proposer.is_some_and(|p| same(by, p))
                    || owner.is_some_and(|o| same(by, o))
            }));
    let reopened = hold_until_now.is_none() && ev == Some("reopen") && since(row.get("at"));
    !told && !answered && !handed && !reopened
}

pub fn close_proposal_stands(
    row: &Map<String, Value>,
    now: f64,
    is_project_lead: impl Fn(&str) -> bool,
) -> bool {
    close_proposal_active(row, Some(now), None, is_project_lead)
}

pub fn close_proposal_unanswered(
    row: &Map<String, Value>,
    seat_aliases: &BTreeMap<String, String>,
    is_project_lead: impl Fn(&str) -> bool,
) -> bool {
    close_proposal_active(row, None, Some(seat_aliases), is_project_lead)
}

fn filed_at_fields(row: &impl RowFields) -> f64 {
    for key in ["ts", "last_updated"] {
        if let Some(at) = row.field(key).and_then(parse_ts_epoch) {
            return at;
        }
    }
    0.0
}

pub fn filed_at(row: &Value) -> f64 {
    filed_at_fields(row)
}

fn progress_at_fields(row: &impl RowFields, owner_lower: &str) -> Option<f64> {
    let touched = match row.field("touched") {
        Some(Value::Object(m)) => m.get("ts").and_then(parse_ts_epoch),
        Some(v) => parse_ts_epoch(v),
        None => None,
    };
    let mut best = touched;
    for key in ["created", "last_updated"] {
        if let Some(at) = row.field(key).and_then(parse_ts_epoch) {
            best = Some(best.map_or(at, |b| b.max(at)));
        }
    }
    if let Some(last) = row.field("at").and_then(parse_ts_epoch) {
        let by = row.field("by").and_then(Value::as_str).unwrap_or("").to_lowercase();
        if by == owner_lower {
            best = Some(best.map_or(last, |b| b.max(last)));
        }
    }
    best
}

pub fn progress_at(row: &Value, owner_lower: &str) -> Option<f64> {
    progress_at_fields(row, owner_lower)
}

/// [`is_drain_priority_row`] over a record's own map: work that only reads, which an advisory-only seat may still take.
pub fn read_only_row(row: &Map<String, Value>) -> bool {
    is_drain_priority_row(row)
}

/// Whether a task row is tagged as independent read/eval/batch work suitable for prioritizing during
/// end-of-cycle API-credit drain: any ref in (`needs:read-only`, `api-drain`) or any
/// label in (`read-only`, `api-drain`), matched case-insensitively after trimming.
fn is_drain_priority_row<R: RowFields>(row: &R) -> bool {
    let has_ref = row
        .field("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|r| {
            let t = r.trim();
            t.eq_ignore_ascii_case("needs:read-only")
                || t.eq_ignore_ascii_case("api-drain")
        });
    if has_ref {
        return true;
    }
    row.field("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|l| {
            let t = l.trim();
            t.eq_ignore_ascii_case("read-only") || t.eq_ignore_ascii_case("api-drain")
        })
}

fn row_title<R: RowFields>(row: &R, rid: &str) -> Option<String> {
    let raw = row.field("title").and_then(Value::as_str)?;
    let clean = compact_text(raw, 80);
    (!clean.is_empty() && clean != rid).then_some(clean)
}

fn has_active_blocker<R: RowFields>(row: &R) -> bool {
    match row.field("operation_blockers") {
        None | Some(Value::Null) => false,
        Some(Value::Array(arr)) => arr
            .iter()
            .any(|b| b.get("state").and_then(Value::as_str) != Some("clear")),
        Some(_) => true,
    }
}

fn has_blocked_marker<R: RowFields>(row: &R, can_unblock: impl Fn(&str) -> bool) -> bool {
    struct View<'a, R: RowFields>(&'a R);
    impl<R: RowFields> crate::row_block::RowMapView for View<'_, R> {
        fn field(&self, key: &str) -> Option<&Value> {
            self.0.field(key)
        }
    }
    crate::row_block::active_row_block(&View(row), &[], can_unblock).is_some()
}

#[derive(Clone, Debug)]
struct FreeRow {
    filed_at: f64,
    rid: String,
    title: Option<String>,
    marks: BTreeSet<String>,
    drain_priority: bool,
}

#[derive(Clone, Debug)]
struct HeldRow {
    filed_at: f64,
    rid: String,
    title: Option<String>,
    drain_priority: bool,
}

/// Single-walk index over open task rows for unclaimed, unstarted-held & stale-claim queries (`idleseatread.Index`).
#[derive(Clone, Debug, Default)]
pub struct IdleIndex {
    held: BTreeMap<String, usize>,
    /// How many of `held` a live stand-down holds.
    stood_down: BTreeMap<String, usize>,
    unstarted: BTreeMap<String, Vec<HeldRow>>,
    free: BTreeMap<String, Vec<FreeRow>>,
    stale: BTreeMap<String, Vec<(usize, f64, String, String)>>,
}

impl IdleIndex {
    pub fn build(rows: &BTreeMap<String, Value>, include_stale: bool) -> Self {
        let empty = BTreeMap::new();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        Self::build_from_with(rows.iter(), include_stale, now, &empty, |a, b| a == b, |_| false, |_, _| false, |_, _| false)
    }

    /// Build over map rows with `stood_down` naming the ids held by a live stand-down (so no caller builds an owed index
    /// without answering it; cached clock-free callers use [`Self::build_maps_resolved`] and filter at wake time).
    pub fn build_maps<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, include_stale: bool, stood_down: impl Fn(&str) -> bool) -> Self {
        let empty = BTreeMap::new();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        Self::build_from_with(rows.iter().map(|(id, row)| (id, row.borrow())), include_stale, now, &empty, |a, b| a == b, stood_down, |_, _| false, |_, _| false)
    }

    /// [`Self::build_maps`] with rename-lineage seat aliases, project alias matching for
    /// close-proposal confirmation checks, project-lead / integrator / owner authority for
    /// `UNBLOCKED:` comments (`can_unblock(project, by)`), and authored project-lead authority for
    /// close-proposal answers (`is_project_lead(project, by)`).
    pub fn build_maps_resolved<R: std::borrow::Borrow<Map<String, Value>>>(
        rows: &BTreeMap<String, R>,
        include_stale: bool,
        seat_aliases: &BTreeMap<String, String>,
        same_project: impl FnMut(&str, &str) -> bool,
        can_unblock: impl Fn(Option<&str>, &str) -> bool,
        is_project_lead: impl Fn(Option<&str>, &str) -> bool,
    ) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        Self::build_from_with(rows.iter().map(|(id, row)| (id, row.borrow())), include_stale, now, seat_aliases, same_project, |_| false, can_unblock, is_project_lead)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_from_with<'a, R: RowFields + 'a>(
        rows: impl IntoIterator<Item = (&'a String, &'a R)>,
        include_stale: bool,
        now: f64,
        seat_aliases: &BTreeMap<String, String>,
        mut same_project: impl FnMut(&str, &str) -> bool,
        stood_down: impl Fn(&str) -> bool,
        can_unblock: impl Fn(Option<&str>, &str) -> bool,
        is_project_lead: impl Fn(Option<&str>, &str) -> bool,
    ) -> Self {
        let mut idx = Self::default();
        for (rid, row) in rows {
            let st = row.field("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(st, "open" | "in_progress") {
                continue;
            }
            let owner = row.field("owner").and_then(Value::as_str).and_then(super::row_owner_str);
            let mut marks = BTreeSet::new();
            let mut carried = matches!(
                row.field("plan_outbox").and_then(|p| p.get("state")).and_then(Value::as_str),
                Some("pending" | "accepted")
            );
            for r in row.field("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                let lower = r.to_lowercase();
                if let Some(holder) = lower.strip_prefix("claimed:") {
                    let placed = row.field("placed").and_then(Value::as_object);
                    let is_lapsed = placed.is_some_and(|p| {
                        let state = p.get("state").and_then(Value::as_str).unwrap_or("");
                        let seat = p.get("seat").and_then(Value::as_str).unwrap_or("");
                        // This claim's placed record matches if state is placed/picked and seat matches the holder
                        let matches_holder = matches!(state, "placed" | "picked") && !seat.is_empty() && seat.eq_ignore_ascii_case(holder);

                        if !matches_holder {
                            return false; // Not this claim's placed record
                        }

                        // Check if it has ended (until <= now)
                        match p.get("until") {
                            None | Some(Value::Null) => 0.0 <= now,
                            Some(v) => v.as_f64().is_none_or(|until| until <= now),
                        }
                    });

                    // Only insert the mark if the claim hasn't lapsed
                    if !is_lapsed {
                        marks.insert(holder.to_owned());
                    }
                } else if r.starts_with("dispatch:") || r.strip_prefix("lane:").is_some_and(|l| !l.is_empty()) {
                    carried = true;
                }
            }
            let is_stood_down = stood_down(rid);
            let mut hold = |seat: &str| {
                *idx.held.entry(seat.to_owned()).or_insert(0) += 1;
                if is_stood_down {
                    *idx.stood_down.entry(seat.to_owned()).or_insert(0) += 1;
                }
            };
            for s in &marks {
                hold(s);
            }
            if let Some(mine) = owner.as_ref().map(|own| own.to_lowercase()).filter(|mine| !marks.contains(mine)) {
                hold(&mine);
            }
            let needs_offer_check = (st == "open" && !carried) || owner.is_none() || include_stale;
            let proj_for_unblock = row.field("project").or_else(|| row.field("about")).and_then(Value::as_str).filter(|p| !p.is_empty());
            let blocked = is_stood_down
                || (needs_offer_check
                    && (has_active_blocker(row)
                        || has_blocked_marker(row, |by| {
                            owner.as_deref().is_some_and(|o| same_seat(o, by, seat_aliases))
                                || row
                                    .field("lead")
                                    .and_then(Value::as_str)
                                    .is_some_and(|l| same_seat(l, by, seat_aliases))
                                || can_unblock(proj_for_unblock, by)
                        })));
            if st == "open" && !carried && !blocked {
                let project = row.field("project").and_then(Value::as_str).filter(|p| !p.is_empty());
                let mut actionable = |seat: &str| {
                    !project.is_some_and(|p| {
                        awaiting_close_fields_with(
                            row,
                            seat,
                            seat_aliases,
                            |prop_proj| same_project(prop_proj, p),
                            &|by| is_project_lead(Some(p), by),
                        )
                    })
                };
                if !marks.is_empty() || owner.as_deref().is_some_and(&mut actionable) {
                    let entry = HeldRow {
                        filed_at: filed_at_fields(row),
                        rid: rid.clone(),
                        title: row_title(row, rid),
                        drain_priority: is_drain_priority_row(row),
                    };
                    if marks.is_empty() {
                        if let Some(own) = owner.as_ref() {
                            idx.unstarted.entry(own.to_lowercase()).or_default().push(entry);
                        }
                    } else {
                        for s in marks.iter() {
                            if actionable(s) {
                                idx.unstarted.entry(s.clone()).or_default().push(entry.clone());
                            }
                        }
                    }
                }
            }
            if let Some(own) = owner {
                let mine = own.to_lowercase();
                if include_stale && !blocked {
                    let only_self = marks.is_empty() || (marks.len() == 1 && marks.contains(&mine));
                    if let Some(scope) = row.field("project").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        if only_self {
                            if let Some(at) = progress_at_fields(row, &mine) {
                                let list = idx.stale.entry(scope.to_lowercase()).or_default();
                                let pos = list.len();
                                list.push((pos, at, rid.clone(), own));
                            }
                        }
                    }
                }
            } else if !blocked {
                if let Some(scope) = row.field("project").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    idx.free
                        .entry(scope.to_lowercase())
                        .or_default()
                        .push(FreeRow {
                            filed_at: filed_at_fields(row),
                            rid: rid.clone(),
                            title: row_title(row, rid),
                            marks,
                            drain_priority: is_drain_priority_row(row),
                        });
                }
            }
        }
        for list in idx.unstarted.values_mut() {
            list.sort_by(|a, b| a.filed_at.total_cmp(&b.filed_at).then_with(|| a.rid.cmp(&b.rid)));
        }
        for list in idx.free.values_mut() {
            list.sort_by(|a, b| a.filed_at.total_cmp(&b.filed_at).then_with(|| a.rid.cmp(&b.rid)));
        }
        idx
    }

    /// Whether `seat` has any unstarted held row or any unclaimed open row in `project`.
    pub fn has_waiting_rows(&self, seat: &str, project: Option<&str>) -> bool {
        let want = seat.to_lowercase();
        if self.unstarted.get(&want).is_some_and(|list| !list.is_empty()) {
            return true;
        }
        let scope = project.map(str::to_lowercase).filter(|s| !s.is_empty());
        scope
            .and_then(|s| self.free.get(&s))
            .is_some_and(|list| list.iter().any(|entry| !entry.marks.contains(&want)))
    }

    /// Waiting rows for an under-cap wake: `seat`'s own unstarted held rows first, then unclaimed rows of `project`,
    /// deduplicated and capped at `limit`, preserving `(filed_at, id)` order (or drain-priority order when draining).
    pub fn waiting_rows(
        &self,
        seat: &str,
        limit: usize,
        project: Option<&str>,
        drain_priority: bool,
    ) -> Vec<(String, Option<String>)> {
        let want = seat.to_lowercase();
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut push = |rid: &str, title: &Option<String>| {
            if out.len() < limit && seen.insert(rid.to_owned()) {
                out.push((rid.to_owned(), title.clone()));
            }
        };
        if let Some(held) = self.unstarted.get(&want) {
            if drain_priority {
                for e in held.iter().filter(|e| e.drain_priority) {
                    push(&e.rid, &e.title);
                }
                for e in held.iter().filter(|e| !e.drain_priority) {
                    push(&e.rid, &e.title);
                }
            } else {
                for e in held {
                    push(&e.rid, &e.title);
                }
            }
        }
        let scope = project.map(str::to_lowercase).filter(|s| !s.is_empty());
        if let Some(sc) = scope.and_then(|s| self.free.get(&s)) {
            if drain_priority {
                for e in sc.iter().filter(|e| e.drain_priority && !e.marks.contains(&want)) {
                    push(&e.rid, &e.title);
                }
                for e in sc.iter().filter(|e| !e.drain_priority && !e.marks.contains(&want)) {
                    push(&e.rid, &e.title);
                }
            } else {
                for e in sc.iter().filter(|e| !e.marks.contains(&want)) {
                    push(&e.rid, &e.title);
                }
            }
        }
        out
    }

    /// Unowned rows of `project` whose `claimed:` mark names a holder `live` accepts: that seat's own, for no other to take.
    pub fn free_held_by(&self, project: Option<&str>, live: impl Fn(&str) -> bool) -> BTreeSet<String> {
        let sc = project.map(str::to_lowercase).and_then(|s| self.free.get(&s));
        sc.into_iter().flatten().filter(|e| e.marks.iter().any(|m| live(m))).map(|e| e.rid.clone()).collect()
    }

    /// Whether `seat` holds a row it is owed work on now: one no live stand-down holds.
    pub fn owes(&self, seat: &str) -> bool {
        let want = seat.to_lowercase();
        let count = |of: &BTreeMap<String, usize>| of.get(&want).copied().unwrap_or(0);
        count(&self.held) > count(&self.stood_down)
    }

    pub fn unclaimed(&self, seat: &str, limit: usize, project: Option<&str>) -> (usize, Vec<String>) {
        self.unclaimed_with_drain(seat, limit, project, false)
    }

    /// Unclaimed candidate rows for `seat`: when `drain_priority` is true, rows carrying independent
    /// read/eval/batch tags (`needs:read-only`, `api-drain`, or label `read-only` /
    /// `api-drain`) rank before ordinary stateful build rows, preserving `(filed_at, id)` tie-break
    /// within each bucket. When `drain_priority` is false, matches `unclaimed` byte-for-byte.
    pub fn unclaimed_with_drain(
        &self,
        seat: &str,
        limit: usize,
        project: Option<&str>,
        drain_priority: bool,
    ) -> (usize, Vec<String>) {
        let want = seat.to_lowercase();
        let scope = project.map(str::to_lowercase).filter(|s| !s.is_empty());
        let mut free = Vec::new();
        if let Some(sc) = scope.and_then(|s| self.free.get(&s)) {
            if drain_priority {
                for entry in sc {
                    if free.len() >= limit {
                        break;
                    }
                    if entry.drain_priority && !entry.marks.contains(&want) {
                        free.push(entry.rid.clone());
                    }
                }
                for entry in sc {
                    if free.len() >= limit {
                        break;
                    }
                    if !entry.drain_priority && !entry.marks.contains(&want) {
                        free.push(entry.rid.clone());
                    }
                }
            } else {
                for entry in sc {
                    if free.len() >= limit {
                        break;
                    }
                    if !entry.marks.contains(&want) {
                        free.push(entry.rid.clone());
                    }
                }
            }
        }
        (self.held.get(&want).copied().unwrap_or(0), free)
    }

    pub fn stale_claims(
        &self,
        seat: &str,
        limit: usize,
        project: Option<&str>,
        cutoff: Option<f64>,
    ) -> Vec<(String, String, f64)> {
        let (Some(proj), Some(cut)) = (project.filter(|s| !s.is_empty()), cutoff) else {
            return Vec::new();
        };
        let want = seat.to_lowercase();
        let Some(entries) = self.stale.get(&proj.to_lowercase()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (_, at, rid, owner) in entries {
            if out.len() >= limit {
                break;
            }
            if *at < cut && owner.to_lowercase() != want {
                out.push((rid.clone(), owner.clone(), *at));
            }
        }
        out
    }
}

#[derive(Clone, Debug, Default)]
pub struct IdleEntry {
    pub since: f64,
    pub at: f64,
    pub rows: Vec<String>,
    pub role: Option<String>,
    pub fresh_s: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct IdleSeatState {
    pub seats: BTreeMap<String, IdleEntry>,
    pub carried: BTreeMap<String, (f64, f64)>,
}

fn role_word(role: Option<&str>) -> &str {
    role.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("UNKNOWN")
}

pub fn is_build_slot(role: Option<&str>) -> bool {
    !is_not_build_slot(role)
}

fn is_not_build_slot(role: Option<&str>) -> bool {
    role.is_some_and(|r| {
        let t = r.trim();
        !t.is_empty() && !t.eq_ignore_ascii_case("worker")
    })
}

impl IdleSeatState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let listening = data.get("listening").and_then(Value::as_bool).unwrap_or(false);
        let held = data.get("held").and_then(Value::as_i64);
        if listening && held == Some(0) {
            let since = if let Some(cur) = self.seats.get(seat) {
                cur.since
            } else if let Some((c_since, c_until)) = self.carried.remove(seat) {
                let after_s = data.get("after_s").and_then(Value::as_f64).unwrap_or(0.0);
                if after_s > 0.0 && ev_at - c_until <= after_s { c_since } else { ev_at }
            } else {
                ev_at
            };
            let rows = data
                .get("rows")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default();
            self.seats.insert(
                seat.to_string(),
                IdleEntry {
                    since,
                    at: ev_at,
                    rows,
                    role: data.get("role").and_then(Value::as_str).map(String::from),
                    fresh_s: data.get("fresh_s").and_then(Value::as_f64),
                },
            );
        } else if let Some(prev) = self.seats.remove(seat) {
            if held.unwrap_or(0) == 0 {
                self.carried.insert(seat.to_string(), (prev.since, ev_at));
            }
        }
    }

    pub fn query(&self, now: f64) -> Vec<String> {
        if self.seats.is_empty() {
            return vec!["idle-seat: no seat reads Listening with zero claimed rows".into()];
        }
        let (mut live, mut stale, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
        for (seat, r) in &self.seats {
            match r.fresh_s {
                None => unknown.push((seat.as_str(), r)),
                Some(w) if now - r.at < w => live.push((seat.as_str(), r)),
                Some(_) => stale.push((seat.as_str(), r)),
            }
        }
        let fmt_row = |seat: &str, r: &IdleEntry| {
            let suffix = if r.rows.is_empty() { String::new() } else { format!(": {}", r.rows.join(", ")) };
            format!(
                "  {seat:<20} {:<8} empty since {}, {} unclaimed row(s){suffix}",
                role_word(r.role.as_deref()),
                clock_day_hm(r.since),
                r.rows.len()
            )
        };
        let mut out = Vec::new();
        let slots: Vec<_> = live.iter().filter(|(_, r)| is_build_slot(r.role.as_deref())).collect();
        let others: Vec<_> = live.iter().filter(|(_, r)| is_not_build_slot(r.role.as_deref())).collect();
        if !slots.is_empty() {
            out.push(format!("idle-seat: {} seat(s) Listening and empty and free build capacity", slots.len()));
            out.extend(slots.iter().map(|(s, r)| fmt_row(s, r)));
        }
        if !others.is_empty() {
            out.push(format!(
                "idle-seat: {} seat(s) Listening and empty but NOT build capacity (a lead routes work; it is not a build slot)",
                others.len()
            ));
            out.extend(others.iter().map(|(s, r)| fmt_row(s, r)));
        }
        if live.is_empty() {
            out.push("idle-seat: no seat reads Listening with zero claimed rows".into());
        }
        if !stale.is_empty() {
            out.push(format!(
                "idle-seat: {} seat(s) whose reading stopped arriving (not a current reading)",
                stale.len()
            ));
            for (seat, r) in stale {
                out.push(format!(
                    "  {seat:<20} {:<8} last read {} ({} ago), {} unclaimed row(s) then",
                    role_word(r.role.as_deref()),
                    clock_day_hm(r.at),
                    format_span(now - r.at),
                    r.rows.len()
                ));
            }
        }
        if !unknown.is_empty() {
            out.push(format!(
                "idle-seat: {} seat(s) whose reading age is unknown (folded before the window rode the event)",
                unknown.len()
            ));
            for (seat, r) in unknown {
                out.push(format!(
                    "  {seat:<20} {:<8} empty since {}, age unknown",
                    role_word(r.role.as_deref()),
                    clock_day_hm(r.since)
                ));
            }
        }
        out
    }
}

pub fn idleseat_wake_text(
    seat: &str,
    rows: &[String],
    after_min: u64,
    stale: &[(String, String, f64)],
    now: f64,
) -> String {
    let mut text = format!(
        "[ACT] @{seat} you have read Listening with no claimed rows for {after_min} min and you have a free lane."
    );
    if !rows.is_empty() {
        text.push_str(&format!(
            " {} unclaimed ledger row(s) are waiting. Take the oldest by its id and make the claim the act: `fab task claim <id>` (it refuses a row another seat holds, naming the holder; a chat post claims nothing): {}.",
            rows.len(),
            rows.join(", ")
        ));
    }
    if !stale.is_empty() {
        let items: Vec<String> = stale
            .iter()
            .map(|(rid, owner, at)| format!("{rid} (held by {owner}, no progress for {})", pk_span(now - at)))
            .collect();
        text.push_str(&format!(
            " {} claimed row(s) of your project show no progress from their holder (stale claims, task.stale_claim_h); take one you can finish with `fab task claim <id>` and say so on the row: {}.",
            stale.len(),
            items.join(", ")
        ));
    }
    text.push_str(" `fleet q idle-seat` names every empty Listening seat.");
    text
}

/// Closing instruction on every under-cap wake so the seat knows how to record a block and stop repeats.
pub const UNDERCAP_ACK_SUFFIX: &str = " If blocked, answer with `fleet chat ack ID blocked --note WHY`.";

/// Wake text for a Listening seat whose running helpers are below its cap while rows wait.
pub fn idleseat_undercap_wake_text(
    seat: &str,
    running: i64,
    cap: i64,
    waiting: &[(String, Option<String>)],
) -> String {
    let items: Vec<String> = waiting
        .iter()
        .map(|(rid, title)| {
            match title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty() && *t != rid.as_str())
            {
                Some(t) => format!("{rid} ({t})"),
                None => rid.clone(),
            }
        })
        .collect();
    format!(
        "[ACT] @{seat} {running} of {cap} lanes running, these rows wait: {}.{UNDERCAP_ACK_SUFFIX}",
        items.join(", ")
    )
}

// ============================================================================
// 7. Rest Live & Reserve Park (`restlive.py` + `reservepark.py`)
// ============================================================================

#[derive(Clone, Debug, Default)]
pub struct RestLiveState {
    pub seats: BTreeMap<String, (String, f64)>,
}

impl RestLiveState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str) else { return };
        if data.get("action").and_then(Value::as_str) == Some("rest") {
            let row = data.get("row").and_then(Value::as_str).unwrap_or("-").to_string();
            self.seats.insert(seat.to_string(), (row, ev_at));
        } else {
            self.seats.remove(seat);
        }
    }

    pub fn query(&self) -> Vec<String> {
        let mut lines = vec![format!("seat-affects: {} seat(s) rested for a row's go-live", self.seats.len())];
        for (seat, (row, at)) in &self.seats {
            lines.push(format!("  {seat:<24} row {row:<12} since {}", clock_day_hm(*at)));
        }
        lines
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReserveParkState {
    pub seats: BTreeMap<String, (String, f64, String)>,
}

impl ReserveParkState {
    pub fn apply(&mut self, ev_at: f64, data: &Value) {
        let Some(seat) = data.get("seat").and_then(Value::as_str) else { return };
        if data.get("action").and_then(Value::as_str) == Some("rest") {
            let fam = data.get("family").and_then(Value::as_str).unwrap_or("-").to_string();
            let why = data.get("why").and_then(Value::as_str).unwrap_or("").to_string();
            self.seats.insert(seat.to_string(), (fam, ev_at, why));
        } else {
            self.seats.remove(seat);
        }
    }

    pub fn query(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "reserve-park: {} seat(s) parked at a pool's hard reserve (capacity.hard_reserve)",
            self.seats.len()
        )];
        for (seat, (fam, at, why)) in &self.seats {
            lines.push(format!("  {seat:<24} {fam:<10} since {}  {why}", clock_day_hm(*at)));
        }
        lines
    }
}

#[cfg(test)]
mod idle_index_build_maps_tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn build_maps_matches_build_identically_over_5000_rows() {
        let mut map_rows: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        for i in 0..4_950usize {
            let Value::Object(m) = json!({
                "id": format!("task/closed-{i:04}"),
                "status": "closed",
                "project": "alpha",
                "owner": "alice",
                "ts": 1_700_000_000.0 + i as f64,
            }) else { unreachable!() };
            map_rows.insert(format!("task/closed-{i:04}"), m);
        }
        for i in 0..50usize {
            let proj = if i % 2 == 0 { "alpha" } else { "beta" };
            let val = match i % 5 {
                0 => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "open",
                    "project": proj,
                    "ts": 1_700_000_100.0 + (50 - i) as f64,
                }),
                1 => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "in_progress",
                    "project": proj,
                    "owner": "alice",
                    "refs": ["claimed:alice"],
                    "touched": {"ts": 1_700_000_010.0 + i as f64},
                }),
                2 => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "open",
                    "project": proj,
                    "owner": "bob",
                    "created": 1_700_000_020.0 + i as f64,
                    "at": 1_700_000_030.0 + i as f64,
                    "by": "bob",
                }),
                3 => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "open",
                    "project": proj,
                    "owner": "unassigned",
                    "refs": ["claimed:carol"],
                    "last_updated": 1_700_000_200.0 + i as f64,
                }),
                _ => json!({
                    "id": format!("task/open-{i:02}"),
                    "status": "in_progress",
                    "project": proj,
                    "owner": "dave",
                    "refs": ["claimed:dave", "claimed:eve"],
                    "last_updated": 1_700_000_005.0 + i as f64,
                }),
            };
            let Value::Object(m) = val else { unreachable!() };
            map_rows.insert(format!("task/open-{i:02}"), m);
        }
        let shared = Arc::new(map_rows);
        let arc_rows: Arc<BTreeMap<String, Arc<Map<String, Value>>>> = Arc::new(
            shared.iter().map(|(k, m)| (k.clone(), Arc::new(m.clone()))).collect(),
        );
        let value_rows: BTreeMap<String, Value> = shared
            .iter()
            .map(|(k, m)| (k.clone(), Value::Object(m.clone())))
            .collect();

        for include_stale in [false, true] {
            let from_values = IdleIndex::build(&value_rows, include_stale);
            let from_maps = IdleIndex::build_maps(&shared, include_stale, |_| false);
            let from_arcs = IdleIndex::build_maps(&arc_rows, include_stale, |_| false);
            for seat in ["alice", "bob", "carol", "dave", "eve", "idle-worker"] {
                for proj in [Some("alpha"), Some("beta"), Some("gamma"), None] {
                    assert_eq!(
                        from_maps.unclaimed(seat, 10, proj),
                        from_values.unclaimed(seat, 10, proj),
                        "unclaimed mismatch for seat={seat} proj={proj:?} include_stale={include_stale}"
                    );
                    assert_eq!(
                        from_arcs.unclaimed(seat, 10, proj),
                        from_values.unclaimed(seat, 10, proj),
                        "arc unclaimed mismatch for seat={seat} proj={proj:?} include_stale={include_stale}"
                    );
                    assert_eq!(
                        from_maps.stale_claims(seat, 10, proj, Some(1_700_000_060.0)),
                        from_values.stale_claims(seat, 10, proj, Some(1_700_000_060.0)),
                        "stale_claims mismatch for seat={seat} proj={proj:?} include_stale={include_stale}"
                    );
                    assert_eq!(
                        from_arcs.stale_claims(seat, 10, proj, Some(1_700_000_060.0)),
                        from_values.stale_claims(seat, 10, proj, Some(1_700_000_060.0)),
                        "arc stale_claims mismatch for seat={seat} proj={proj:?} include_stale={include_stale}"
                    );
                }
            }
        }
        assert_eq!(Arc::strong_count(&shared), 1);
        assert_eq!(Arc::strong_count(&arc_rows), 1);
    }

}
