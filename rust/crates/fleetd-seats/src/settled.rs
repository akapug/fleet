//! Written by the seat with `fleet seat settled add|set|drop` (crate::duty); read by the inline compaction carry file
//! (fleetd-hooks powercompact/fallback.rs), the compaction hook carry (powercompact/attach.rs and facts/seat.rs) and the
//! fold notice (duty/folding.rs).

use serde_json::{Map, Value};
use std::path::Path;

pub const FIELD: &str = "settled";
/// The bytes the whole block may take; `add` and `set` refuse past it, so what is carried is whole. 0 carries nothing.
pub const SETTING: &str = "compaction.settled_bytes";
pub const DEFAULT_BYTES: usize = 1800;
pub const HEAD_PREFIX: &str = "SETTLED WITH THE OWNER";
pub const HEAD: &str = "SETTLED WITH THE OWNER (your own list, fleet seat settled; what was agreed, change a line at once when he corrects it):";
pub const UNKNOWN: &str = "SETTLED WITH THE OWNER: UNKNOWN, your seat record did not read; ask again: fleet seat settled";

pub fn budget(setting: Option<&Value>) -> usize {
    setting.and_then(Value::as_i64).map_or(DEFAULT_BYTES, |n| usize::try_from(n).unwrap_or(0))
}

pub fn entries(record: &Map<String, Value>) -> Vec<Value> {
    record.get(FIELD).and_then(Value::as_array).cloned().unwrap_or_default()
}

/// One entry as it is carried: one line with its day.
pub fn line(entry: &Value) -> String {
    let part = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or("?");
    format!("- {} ({})", part("text"), part("date"))
}

/// The list as it is carried, "" when it is empty or `budget` is 0. Lines past a budget lowered since they were written are
/// counted and named, never cut.
pub fn block(entries: &[Value], budget: usize) -> String {
    let lines: Vec<String> = entries.iter().map(line).collect();
    crate::best::pack_block(HEAD, &lines, budget, SETTING, "fleet seat settled")
}

/// The one line that stands for a list with no room in an answer; "" when `block` holds no SETTLED section.
pub fn pointer(block: &str) -> &'static str {
    if block.lines().any(|l| l.starts_with(HEAD_PREFIX)) {
        "SETTLED: your settled list did not fit beside the owner's words here; show it now: fleet seat settled"
    } else {
        ""
    }
}

/// `text` without a leading SETTLED block (and its separating blank line), for in-place head refreshes of carry files.
pub fn without_block(text: &str) -> &str {
    if !text.starts_with(HEAD_PREFIX) {
        return text;
    }
    text.find("\n\n").map_or("", |at| &text[at + 2..])
}

/// What the block starts a line with when it holds less than the list, on purpose and said so.
pub const SHORT: [&str; 2] = ["SETTLED: your settled list did not fit", "more past compaction.settled_bytes="];

/// `seat`'s list off its record; Err says why the record does not read.
pub fn list(global_dir: &Path, state_root: &Path, seat: &str) -> Result<Vec<Value>, String> {
    crate::best::record(global_dir, state_root, seat).map(|record| record.map_or_else(Vec::new, |record| entries(&record)))
}

/// `seat`'s block off its record. A record that does not read says so: the seat must not take silence for an empty list.
pub fn carried(global_dir: &Path, state_root: &Path, seat: &str, setting: Option<&Value>) -> String {
    let budget = budget(setting);
    if budget == 0 {
        return String::new();
    }
    match list(global_dir, state_root, seat) {
        Ok(list) => block(&list, budget),
        Err(_) => UNKNOWN.to_owned(),
    }
}
