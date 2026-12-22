//! The seat's own open P0/P1 task rows as a carry block: a fold, a relaunch and a turn-start inject name each of the seat's open P0/P1 rows by id, title and next act, so a seat comes back from a compaction or a restart already knowing the urgent rows it holds.
//!
//! The rows are task-fold records (`fleetd-tasks` `Tasks::open_rows()`), injected through a seam by the front (this
//! crate sits below fleetd-tasks) and read directly by fleetd-hooks from its bound task fold. Nothing here invents a
//! row: an unbound or unreadable reader leaves the carry as it was.

use serde_json::Value;

const TITLE_CHARS: usize = 140;
const NEXT_CHARS: usize = 240;
/// Default byte bound for a first-turn or fold-notice open-row block: fits a busy seat's top P0/P1 rows with an
/// explicit overflow pointer so a 20+ row seat does not bloat its argv, typed turn, or fold notice.
pub const DEFAULT_CARRY_MAX_BYTES: usize = 4096;
const HEADER: &str = "Open P0/P1 rows you hold:";

fn cut(text: &str, max: usize) -> String {
    let flat: Vec<char> = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().collect();
    if flat.len() <= max {
        return flat.into_iter().collect();
    }
    let mut s: String = flat.into_iter().take(max.saturating_sub(3)).collect();
    s.push_str("...");
    s
}

/// A row is closed when its state says done/abandoned or its `closed` stamp is set: it never carries.
pub fn is_open(row: &Value) -> bool {
    let state = row.get("state").and_then(Value::as_str).unwrap_or("");
    if matches!(state, "done" | "abandoned") {
        return false;
    }
    !matches!(
        row.get("closed"),
        Some(v) if !v.is_null() && *v != Value::Bool(false) && v.as_str() != Some("")
    )
}

/// The row's owner, trimmed; "" when none.
fn row_owner(row: &Value) -> &str {
    row.get("owner").and_then(Value::as_str).unwrap_or("").trim()
}

fn row_priority_rank(row: &Value) -> Option<(u8, &'static str)> {
    let raw = row.get("priority").and_then(Value::as_str).unwrap_or("").trim();
    if raw.eq_ignore_ascii_case("P0") {
        Some((0, "P0"))
    } else if raw.eq_ignore_ascii_case("P1") {
        Some((1, "P1"))
    } else {
        None
    }
}

/// How many open rows `seat` owns in `rows` (the count a restart's `{held}` names).
pub fn open_count_for(rows: &[Value], seat: &str) -> usize {
    let seat = seat.trim();
    if seat.is_empty() {
        return 0;
    }
    rows.iter().filter(|r| is_open(r) && row_owner(r).eq_ignore_ascii_case(seat)).count()
}

/// Whether `seat` owns any open P0 or P1 row in `rows`.
pub fn has_p0_p1(rows: &[Value], seat: &str) -> bool {
    let seat = seat.trim();
    if seat.is_empty() {
        return false;
    }
    rows.iter()
        .any(|r| is_open(r) && row_owner(r).eq_ignore_ascii_case(seat) && row_priority_rank(r).is_some())
}

pub fn p0_p1_block(rows: &[Value], seat: &str) -> String {
    p0_p1_block_within(rows, seat, 0)
}

/// The same carry block bounded to `max_bytes` UTF-8 bytes (`0` = uncapped). When not every row fits, keeps leading
/// P0-first rows and closes with an explicit overflow line naming `fab task list --mine`; when not even one row fits,
/// falls back to a one-line count pointer if it fits, else `""`. Never exceeds `max_bytes` when `max_bytes > 0`.
pub fn p0_p1_block_within(rows: &[Value], seat: &str, max_bytes: usize) -> String {
    let seat = seat.trim();
    if seat.is_empty() {
        return String::new();
    }
    let mut picked: Vec<(u8, &'static str, &Value)> = rows
        .iter()
        .filter(|r| is_open(r) && row_owner(r).eq_ignore_ascii_case(seat))
        .filter_map(|r| row_priority_rank(r).map(|(rank, label)| (rank, label, r)))
        .collect();
    if picked.is_empty() {
        return String::new();
    }
    picked.sort_by_key(|(rank, _, _)| *rank);
    let mut row_lines = Vec::with_capacity(picked.len());
    for (_, priority, row) in picked {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("?").trim();
        let title = cut(row.get("title").and_then(Value::as_str).unwrap_or(""), TITLE_CHARS);
        let next = cut(row.get("next").and_then(Value::as_str).unwrap_or(""), NEXT_CHARS);
        let mut line = format!("- {priority} {id}: {title}");
        if !next.is_empty() {
            line.push_str(" — next: ");
            line.push_str(&next);
        }
        row_lines.push(line);
    }
    let full = std::iter::once(HEADER.to_string()).chain(row_lines.iter().cloned()).collect::<Vec<_>>().join("\n");
    if max_bytes == 0 || full.len() <= max_bytes {
        return full;
    }
    let overflow = |n: usize| format!("... and {n} more open P0/P1 row(s) (fab task list --mine)");
    let total = row_lines.len();
    let mut kept = vec![HEADER.to_string()];
    let mut used = HEADER.len();
    for (idx, line) in row_lines.iter().enumerate() {
        let remaining = total - (idx + 1);
        let need_footer = if remaining > 0 { 1 + overflow(remaining).len() } else { 0 };
        if used + 1 + line.len() + need_footer <= max_bytes {
            used += 1 + line.len();
            kept.push(line.clone());
        } else {
            break;
        }
    }
    if kept.len() > 1 {
        let omitted = total - (kept.len() - 1);
        if omitted > 0 {
            kept.push(overflow(omitted));
        }
        return kept.join("\n");
    }
    let pointer = format!("Open P0/P1 rows you hold: {total} row(s) (fab task list --mine)");
    if pointer.len() <= max_bytes {
        return pointer;
    }
    String::new()
}
