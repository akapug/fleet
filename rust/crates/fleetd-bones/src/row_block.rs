//! One pure reader shared by `fleetd-bones` (`IdleIndex`), `fleetd-tasks` (`actuator::row_block`, `offer`, `lanefill`,
//! `paused`, `laneend`), and `fleetd-planner` (`board`, `width`, `plan`, `rowmove`) so lane-fill, mover, and `fleet plan`
//! always agree on whether a task row is blocked.
//!
//! Rules:
//! 1. A `BLOCKED:` line whose reason is the seat's own helper/subagent/lane cap (or "full house") holds nothing.
//! 2. Any other `BLOCKED:` comment ends when followed by a later `UNBLOCKED:` comment by the row's owner or lead
//!    (including project lead, integrator, or human owner), OR by a non-sweep handoff after the block.
//! 3. A machine ordered-rest bounce (`ev == "handoff"`, `by == "fleetd"`) returning the row to the same seat that wrote
//!    the block does NOT lift it.
//! 4. A later `BLOCKED:` comment after `UNBLOCKED:` or handoff holds the row again.
//! 5. A row whose `next` act opens with a non-cap `BLOCKED:` stays blocked unless a later `UNBLOCKED:` comment by the
//!    owner or lead clears it.
//! 6. An `UNBLOCKED:` by `fleetd` is the block's own end (`fleetd-tasks::resident::blockend`): the one it waits for has
//!    answered, what it names has come, or its bound is over. No other word of a machine lifts anything.

#![forbid(unsafe_code)]

use crate::seat_passes::parse_ts_epoch;
use serde_json::{Map, Value};

/// Minimal field-lookup trait implemented by both `Map<String, Value>` and `Value` so callers never clone a row.
pub trait RowMapView {
    fn field(&self, key: &str) -> Option<&Value>;
}

impl RowMapView for Map<String, Value> {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
}

impl RowMapView for Value {
    fn field(&self, key: &str) -> Option<&Value> {
        self.as_object()?.get(key)
    }
}

/// One block-lifecycle signal parsed from a task comment.
#[derive(Clone, Debug, PartialEq)]
enum CommentKind {
    /// Non-cap `BLOCKED:` / `BLOCKED (proven):` with its trimmed reason (<= 200 chars), and the whole comment it stands in.
    Blocked { reason: String, said: String },
    /// `UNBLOCKED:` directive on its own line.
    Unblocked,
    /// Legacy `"handed from <old> to <new>..."` comment written by `fab task handoff`.
    Handoff,
}

/// One chronological signal from an archived or inline comment.
#[derive(Clone, Debug, PartialEq)]
pub struct CommentEvent {
    kind: CommentKind,
    by: String,
    at: Option<f64>,
}

fn strip_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let bytes = s.as_bytes();
    let p = prefix.as_bytes();
    (bytes.len() >= p.len() && bytes[..p.len()].eq_ignore_ascii_case(p)).then(|| &s[p.len()..])
}

/// `(?im)^[ \t]*BLOCKED(?:[ \t]*\(proven\))?[ \t]*:[ \t]*(\S.*)$`, returning at most 200 chars of the reason.
fn blocked_line(line: &str) -> Option<String> {
    let t = line.trim_start_matches([' ', '\t']);
    let rest = strip_ascii_ci(t, "BLOCKED")?.trim_start_matches([' ', '\t']);
    let rest = strip_ascii_ci(rest, "(proven)").map_or(rest, |r| r.trim_start_matches([' ', '\t']));
    let captured = rest.strip_prefix(':')?.trim_start_matches([' ', '\t']);
    captured.chars().next().filter(|c| !c.is_whitespace())?;
    Some(captured.trim().chars().take(200).collect())
}

/// `(?im)^[ \t]*UNBLOCKED(?:[ \t]*\([^)]*\))?[ \t]*:` on a comment line.
fn unblocked_line(line: &str) -> bool {
    let t = line.trim_start_matches([' ', '\t']);
    let Some(rest) = strip_ascii_ci(t, "UNBLOCKED") else {
        return false;
    };
    let mut rest = rest.trim_start_matches([' ', '\t']);
    if let Some(after_open) = rest.strip_prefix('(') {
        let Some(close) = after_open.find(')') else {
            return false;
        };
        rest = after_open[close + 1..].trim_start_matches([' ', '\t']);
    }
    rest.starts_with(':')
}

/// Whether `reason` describes the seat's own helper/subagent/lane cap or full house (never a real row block).
fn is_own_helper_cap_reason(reason: &str) -> bool {
    let low = reason.to_ascii_lowercase();
    const DIRECT: &[&str] = &[
        "subagent cap",
        "helper cap",
        "own helper cap",
        "lane cap",
        "own cap",
        "live subagent",
        "full house",
        "capacity is at its limit",
        "capacity is full",
    ];
    if DIRECT.iter().any(|needle| low.contains(needle)) {
        return true;
    }
    const BUDGET_WORDS: &[&str] = &["full", "limit", "reached", "exhausted", "no free", "busy", "occupied", "at cap"];
    if low.contains("lane budget") && BUDGET_WORDS.iter().any(|w| low.contains(w)) {
        return true;
    }
    const SLOT_PHRASES: &[&str] = &[
        "slots are working",
        "all slots",
        "no free slot",
        "no free place",
        "every free place",
        "next free slot",
        "at its cap",
        "at my cap",
        "at cap",
    ];
    const SLOT_CONTEXT: &[&str] = &[
        "helper",
        "subagent",
        "lane",
        "spawn",
        "cap",
        "limit",
        "capacity",
        "slot",
        "place",
    ];
    SLOT_PHRASES.iter().any(|p| low.contains(p)) && SLOT_CONTEXT.iter().any(|c| low.contains(c))
}

/// Legacy handoff comment written by `fleetd-tasks::handoff::legacy_handoff`.
pub fn is_handoff_comment(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("handed from ") && t.contains(" to ")
}

/// Extract chronological block/unblock/handoff signals from one comment JSON object.
pub fn comment_events(comment: &Value) -> Vec<CommentEvent> {
    let text = comment.get("text").and_then(Value::as_str).unwrap_or("");
    let by = comment.get("by").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let at = comment.get("at").or_else(|| comment.get("ts")).and_then(parse_ts_epoch);
    let mut out = Vec::new();
    if is_handoff_comment(text) {
        out.push(CommentEvent { kind: CommentKind::Handoff, by: by.clone(), at });
    }
    for line in text.lines() {
        if unblocked_line(line) {
            out.push(CommentEvent { kind: CommentKind::Unblocked, by: by.clone(), at });
        } else if let Some(reason) = blocked_line(line) {
            if !is_own_helper_cap_reason(&reason) {
                out.push(CommentEvent { kind: CommentKind::Blocked { reason, said: text.to_owned() }, by: by.clone(), at });
            }
        }
    }
    out
}

/// Whether `comment` carries an `UNBLOCKED:` line, whoever wrote it.
pub fn unblocks(comment: &Value) -> bool {
    comment_events(comment).iter().any(|e| e.kind == CommentKind::Unblocked)
}

/// Machine sweep author for ordered-rest bounce handoffs (`fleetd-tasks::handoff::SWEEP_BY`).
const MACHINE_SWEEP_BY: &str = "fleetd";

/// Default `can_unblock` predicate over fields directly on the row: current row `owner`, optional row `lead`,
/// and any extra authorized seats/owner names supplied by the caller.
pub fn is_row_owner_or_extra(row: &impl RowMapView, by: &str, extra: &[String]) -> bool {
    let actor = by.trim();
    if actor.is_empty() {
        return false;
    }
    if row
        .field("owner")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|o| o.eq_ignore_ascii_case(actor))
    {
        return true;
    }
    if row
        .field("lead")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|l| l.eq_ignore_ascii_case(actor))
    {
        return true;
    }
    extra.iter().any(|allowed| !allowed.is_empty() && allowed.eq_ignore_ascii_case(actor))
}

pub fn after_wait(row: &impl RowMapView) -> Option<String> {
    after_wait_at(row, f64::NAN)
}

pub fn after_wait_at(row: &impl RowMapView, now: f64) -> Option<String> {
    if row.field("after_freed").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let items: Vec<&str> = row.field("after")?.as_array()?.iter().filter_map(Value::as_str).collect();
    if items.is_empty() {
        return None;
    }
    if now.is_finite()
        && items.iter().all(|item| {
            item.strip_prefix("at:")
                .and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc)
                .is_some_and(|ts| ts.as_unix_f64() <= now)
        })
    {
        return None;
    }
    Some(format!("waits for {}", items.join(", ")))
}

/// The standing `BLOCKED:` of a row: its reason, who wrote it and when (both empty for one that opens the `next` act).
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveBlock {
    pub reason: String,
    /// All its author wrote with it (the whole comment, or the whole `next` act): `reason` is one line for display, and what
    /// guards a block reads this. One the program put back keeps the words of the seat that set it.
    pub said: String,
    pub by: String,
    pub at: Option<f64>,
    pub refused_unblock_by: Option<String>,
}

/// Evaluate whether `row` carries an active (non-cap, un-cleared) `BLOCKED:` act or comment.
///
/// `archived_events` holds chronological [`CommentEvent`]s extracted from `comment_archives` (empty if none).
/// `can_unblock` returns `true` iff `by` is authorized to lift a block via `UNBLOCKED:` (row owner, project lead,
/// integrator, or human owner).
pub fn active_row_block(
    row: &impl RowMapView,
    archived_events: &[CommentEvent],
    can_unblock: impl Fn(&str) -> bool,
) -> Option<String> {
    active_row_block_at(row, archived_events, can_unblock, f64::NAN)
}

/// [`active_row_block`] at wall clock `now`: passes `now` to [`after_wait_at`] so passed `at:STAMP` waits clear immediately.
pub fn active_row_block_at(
    row: &impl RowMapView,
    archived_events: &[CommentEvent],
    can_unblock: impl Fn(&str) -> bool,
    now: f64,
) -> Option<String> {
    after_wait_at(row, now).or_else(|| {
        active_block(row, archived_events, can_unblock).map(|b| match b.refused_unblock_by {
            Some(by) => {
                let reason = b.reason.trim_end_matches(['.', '!', '?']);
                format!(
                    "{reason}. An UNBLOCKED by {by} was not accepted: only the row's owner, its lead, its project's lead, the integrator, or the owner may lift it."
                )
            }
            None => b.reason,
        })
    })
}

/// [`active_row_block`] for the `BLOCKED:` words alone, with their author and time.
pub fn active_block(
    row: &impl RowMapView,
    archived_events: &[CommentEvent],
    can_unblock: impl Fn(&str) -> bool,
) -> Option<ActiveBlock> {
    // Active block: (reason, blocked_by, blocked_at, from_next_act).
    let next = row.field("next").and_then(Value::as_str);
    let mut active: Option<(String, String, Option<f64>, bool)> = next
        .and_then(|act| blocked_line(act.lines().next().unwrap_or("")))
        .filter(|reason| !is_own_helper_cap_reason(reason))
        .map(|reason| (reason, String::new(), None, true));
    let mut whole = next.filter(|_| active.is_some()).unwrap_or("").to_owned();
    let mut refused_unblock_by: Option<String> = None;

    let mut apply = |active: &mut Option<(String, String, Option<f64>, bool)>, ev: &CommentEvent| match &ev.kind {
        CommentKind::Blocked { reason, said } => {
            if whole.is_empty() || !ev.by.eq_ignore_ascii_case(MACHINE_SWEEP_BY) {
                whole.clone_from(said);
            }
            *active = Some((reason.clone(), ev.by.clone(), ev.at, false));
        }
        CommentKind::Unblocked => {
            if can_unblock(&ev.by) || ev.by.eq_ignore_ascii_case(MACHINE_SWEEP_BY) {
                *active = None;
            } else {
                refused_unblock_by = Some(ev.by.clone());
            }
        }
        CommentKind::Handoff => {
            if active.as_ref().is_some_and(|(_, _, _, from_next)| !from_next)
                && !ev.by.eq_ignore_ascii_case(MACHINE_SWEEP_BY)
            {
                *active = None;
            }
        }
    };

    for ev in archived_events {
        apply(&mut active, ev);
    }
    for comment in row.field("comments").and_then(Value::as_array).into_iter().flatten() {
        for ev in comment_events(comment) {
            apply(&mut active, &ev);
        }
    }

    let (reason, blocked_by, blocked_at, from_next) = active?;
    if !from_next && handoff_after_block(row, &blocked_by, blocked_at) {
        return None;
    }
    Some(ActiveBlock { reason, said: whole, by: blocked_by, at: blocked_at, refused_unblock_by })
}

/// The reason of the `BLOCKED:` line `text` carries, None for none or the seat's own cap.
pub fn block_said(text: &str) -> Option<String> {
    text.lines().filter_map(blocked_line).find(|why| !is_own_helper_cap_reason(why))
}

/// Whether a native row-level handoff occurred after `blocked_at`, excluding a `fleetd` ordered-rest bounce back to
/// the same seat that wrote the block.
fn handoff_after_block(row: &impl RowMapView, blocked_by: &str, blocked_at: Option<f64>) -> bool {
    let ev = row.field("ev").and_then(Value::as_str).unwrap_or("");
    let ev_by = row.field("by").and_then(Value::as_str).unwrap_or("").trim();
    let owner = row.field("owner").and_then(Value::as_str).unwrap_or("").trim();
    let ev_at = row.field("at").or_else(|| row.field("ts")).and_then(parse_ts_epoch);
    let is_after = |t: f64| match blocked_at {
        Some(b) => t > b,
        None => true,
    };

    // Arm A: current row event is a non-sweep handoff after the block.
    if ev == "handoff" && !ev_by.eq_ignore_ascii_case(MACHINE_SWEEP_BY) && ev_at.is_some_and(is_after) {
        return true;
    }

    // Arm B: persistent custody/handoff timestamp strictly after the block (survives later comments).
    let custody_at = [
        row.field("custody_updated"),
        row.field("custody").and_then(|c| c.get("updated")),
        row.field("handoff_at"),
        row.field("takeover").and_then(|t| t.get("ts")),
    ]
    .into_iter()
    .flatten()
    .filter_map(parse_ts_epoch)
    .filter(|t| t.is_finite())
    .reduce(f64::max);

    let Some(cust_t) = custody_at else {
        return false;
    };
    let Some(blk_t) = blocked_at else {
        return false;
    };
    if cust_t <= blk_t {
        return false;
    }
    // Machine ordered-rest bounce back to the same seat that blocked it is NOT a handoff to new ownership.
    if ev == "handoff" && ev_by.eq_ignore_ascii_case(MACHINE_SWEEP_BY) && !blocked_by.is_empty() && owner.eq_ignore_ascii_case(blocked_by) {
        return false;
    }
    // If the block author is known and still owns the row (e.g. an earlier fleetd ordered-rest return followed by a
    // comment), do not treat the passive custody timestamp as lifting their own block.
    if !blocked_by.is_empty() && !owner.is_empty() && owner.eq_ignore_ascii_case(blocked_by) {
        return false;
    }
    true
}
