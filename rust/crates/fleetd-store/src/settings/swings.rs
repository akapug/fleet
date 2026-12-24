//! The swings are read from the ledger `settings history` already reads (`settings-changes.jsonl`, own and
//! sibling), row by row: a write whose value equals a value the key held earlier is a RETURN.
//! `land.queue.train_max` came back to 12 four times in a week and nobody could say why until the writer said so at
//! the next change.
//!
//! This is a NOTE, never a refusal (GUARD): closing a door must not wait. Three or more returns and the next write
//! prints them with who and why, and asks for the harm on the OTHER side (`--other-side TEXT`) and the number that
//! watches it (`--watches TEXT`); both store with the change. Fewer than three returns print nothing.

use std::fs;
use std::path::Path;

use super::products::Product;
use super::val::{self, Value};

/// A key says so at three or more returns to an earlier value; fewer than three print nothing.
pub const MIN_RETURNS: usize = 3;

/// One return: the write that took the key back to a value it had held, with who wrote it and why.
#[derive(Clone, Debug)]
pub struct Swing {
    pub ts: String,
    pub product: String,
    pub op: String,
    pub from: String,
    pub to: String,
    pub who: String,
    pub why: String,
}

impl Swing {
    /// The ledger's own shape, so a swing reads like the `settings history` row it came from.
    fn line(&self, key: &str) -> String {
        format!("{}  {}  {} {}: {} -> {} by {}: {}", self.ts, self.product, self.op, key, self.from, self.to, self.who, self.why)
    }
}

/// The returns to an earlier value the two ledgers recorded for `key`, oldest first.
///
/// A `readback` row is a reading, not a write, so it never counts as a return and never enters the value the key held.
/// Every row is read: a ledger that does not open, or a line that is not JSON, adds nothing (as `history_lines` does).
pub fn returns(product: &Product, key: &str) -> Vec<Swing> {
    let mut rows = read_rows(&product.changes_path(), key);
    if let Some(other) = product.other_changes_path() {
        rows.extend(read_rows(&other, key));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    // The values the key has held, older entries first: a write onto one of them is a return.
    let mut held: Vec<Value> = Vec::new();
    for (_, obj) in rows {
        let op = obj
            .get("op")
            .or_else(|| obj.get("action"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        // A readback is what a dial's trial reads back, not a change of the key.
        if op == "readback" {
            continue;
        }
        let Some([was, new]) = obj.get("change").and_then(val::as_list) else {
            continue;
        };
        // A non-change write (e.g. extending `--until` or `--pin` at the current value) did not swing away and come back.
        if val::py_eq(was, new) {
            held.push(was.clone());
            continue;
        }
        let returned = held.iter().any(|v| val::py_eq(v, new));
        held.push(was.clone());
        held.push(new.clone());
        if !returned {
            continue;
        }
        let text = |field: &str| obj.get(field).and_then(Value::as_str).unwrap_or("").to_string();
        let mut who = text("who");
        if who.is_empty() {
            who = text("by");
        }
        let mut why = text("why");
        if why.is_empty() {
            why = text("because");
        }
        out.push(Swing {
            ts: text("ts"),
            product: text("product"),
            op,
            from: val::repr_py(was),
            to: val::repr_py(new),
            who,
            why,
        });
    }
    out
}

/// The swings note a successful `set` prints for `key`: empty when the key has fewer than `MIN_RETURNS` returns, or no
/// history at all. It asks for the other side's harm and the watching number and says it waits for nothing.
pub fn note(product: &Product, key: &str) -> Vec<String> {
    let swings = returns(product, key);
    if swings.len() < MIN_RETURNS {
        return vec![];
    }
    let mut out = vec![format!(
        "  swings: {key} came back to an earlier value {} times ({} and {}'s ledgers, oldest first)",
        swings.len(),
        product.name,
        product.other_name.unwrap_or("other")
    )];
    for swing in &swings {
        out.push(format!("    {}", swing.line(key)));
    }
    out.push(
        "  what does the other side lose? name it with --other-side TEXT and the number that watches it with \
         --watches TEXT; the row stores both. A note: it never waits on the write, and an unanswered ask still writes."
            .to_string(),
    );
    out
}

/// Every row of `path` for `key` that carries a `change` pair, as `(ts, row)`. A row is read one line at a time
/// (`fleetd_infra::lines`), never the ledger whole, and filtered to `key` before retaining: a 64 MiB ledger answering
/// one key holds only that key's rows (the tooth `history_lines` carries). Every product's row in the ledger reads, as
/// `history_lines` reads them: the row names the store that recorded it.
pub(super) fn read_rows(path: &Path, key: &str) -> Vec<(String, Value)> {
    match super::changes_cache::load(path) {
        Ok(super::changes_cache::LedgerRead::Cached(cached)) => {
            let mut out = Vec::new();
            if let Some(items) = cached.change_rows_by_key.get(key) {
                for (ts, raw) in items {
                    if let Ok(obj) = val::loads_strict(raw) {
                        out.push((ts.clone(), obj));
                    }
                }
            }
            return out;
        }
        Ok(super::changes_cache::LedgerRead::Absent) | Err(_) => return vec![],
        Ok(super::changes_cache::LedgerRead::TooLarge) => {}
    }
    // fail-open-allow: a swings note is a note; a ledger that does not open prints nothing rather than refusing the write
    let Ok(file) = fs::File::open(path) else {
        return vec![];
    };
    let mut out = Vec::new();
    // fail-open-allow: a swings note is a note; a ledger that does not read prints nothing rather than refusing the write
    for line in fleetd_infra::lines::Lines::new(file, 0).text() {
        let Ok(line) = line else {
            return out;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains(key) {
            continue;
        }
        let Ok(obj) = val::loads_strict(trimmed) else {
            continue;
        };
        if obj.get("key").and_then(Value::as_str) != Some(key) {
            continue;
        }
        if obj.get("change").and_then(val::as_list).is_none() {
            continue;
        }
        let ts = obj.get("ts").and_then(Value::as_str).unwrap_or("").to_string();
        out.push((ts, obj));
    }
    out
}