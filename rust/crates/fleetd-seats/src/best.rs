//! Written by the seat with `fleet seat best add` (crate::duty); read by the compaction carry (fleetd-hooks powercompact and
//! facts/seat.rs) and the fold notice (duty/folding.rs). The owner's words keep their room first: where the list does not
//! fit, [`pointer`] stands in its place and names the command that shows it.

use serde_json::{Map, Value};
use std::path::Path;

pub const FIELD: &str = "best_ever";
/// The bytes the whole block may take; `add` refuses past it, so what is carried is whole. 0 carries nothing.
pub const SETTING: &str = "compaction.best_ever_bytes";
pub const DEFAULT_BYTES: usize = 900;
pub const HEAD: &str = "BEST EVER, measured (your own list, fleet seat best; compare before you set a bar):";

pub fn budget(setting: Option<&Value>) -> usize {
    setting.and_then(Value::as_i64).map_or(DEFAULT_BYTES, |n| usize::try_from(n).unwrap_or(0))
}

pub fn entries(record: &Map<String, Value>) -> Vec<Value> {
    record.get(FIELD).and_then(Value::as_array).cloned().unwrap_or_default()
}

/// One entry as it is carried.
pub fn line(entry: &Value) -> String {
    let part = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or("?");
    format!("- {} ({}, {}); reached: {}; killed by: {}", part("value"), part("date"), part("source"), part("reached"), part("killed"))
}

/// Pack a titled list of whole lines into `budget` bytes; lines past a budget lowered since they were written are
/// counted and named, never cut. Shared by [`block`] and `crate::settled::block`.
pub(crate) fn pack_block(head: &str, lines: &[String], budget: usize, setting: &str, cmd: &str) -> String {
    if lines.is_empty() || budget == 0 {
        return String::new();
    }
    let whole = std::iter::once(head).chain(lines.iter().map(String::as_str)).collect::<Vec<_>>().join("\n");
    if whole.len() <= budget {
        return whole;
    }
    let (mut out, mut kept) = (head.to_owned(), 0);
    for l in lines {
        if out.len() + 1 + l.len() > budget {
            break;
        }
        out.push('\n');
        out.push_str(l);
        kept += 1;
    }
    format!("{out}\n({} more past {setting}={budget}; all of them: {cmd})", lines.len() - kept)
}

/// The list as it is carried, "" when it is empty or `budget` is 0. Lines past a budget lowered since they were written are
/// counted and named, never cut.
pub fn block(entries: &[Value], budget: usize) -> String {
    let lines: Vec<String> = entries.iter().map(line).collect();
    pack_block(HEAD, &lines, budget, SETTING, "fleet seat best")
}

/// The one line that stands for a list with no room in an answer; "" for no list. `block` may hold more than the list
/// (SETTLED and REALM TURNINGS ride beside it), so any line opening with BEST EVER gets this line.
pub fn pointer(block: &str) -> &'static str {
    if block.lines().any(|l| l.starts_with("BEST EVER")) { "BEST EVER: your measured list did not fit beside the owner's words here; show it now: fleet seat best" } else { "" }
}

/// What the block starts a line with when it holds less than the list, on purpose and said so.
pub const SHORT: [&str; 2] = ["BEST EVER: your measured list did not fit", "more past compaction.best_ever_bytes="];

/// `seat`'s record as a map, None when it has none; Err says why it does not read.
pub fn record(global_dir: &Path, state_root: &Path, seat: &str) -> Result<Option<Map<String, Value>>, String> {
    let register = crate::record::Register::new(state_root.join("seats"), global_dir.join("seats")).with_global_dir(global_dir);
    match register.peek_map(seat) {
        Ok(Some(record)) => record.get("error").map_or_else(|| Ok(Some(record.clone())), |e| Err(e.as_str().map_or_else(|| e.to_string(), str::to_owned))),
        Ok(None) => Ok(None),
        Err(why) => Err(why.to_string()),
    }
}

/// `seat`'s list off its record; Err says why the record does not read.
pub fn list(global_dir: &Path, state_root: &Path, seat: &str) -> Result<Vec<Value>, String> {
    record(global_dir, state_root, seat).map(|record| record.map_or_else(Vec::new, |record| entries(&record)))
}

/// `seat`'s block off its record. A record that does not read says so: the seat must not take silence for an empty list.
pub fn carried(global_dir: &Path, state_root: &Path, seat: &str, setting: Option<&Value>) -> String {
    let budget = budget(setting);
    if budget == 0 {
        return String::new();
    }
    match list(global_dir, state_root, seat) {
        Ok(list) => block(&list, budget),
        Err(_) => "BEST EVER: UNKNOWN, your seat record did not read; ask again: fleet seat best".to_owned(),
    }
}
