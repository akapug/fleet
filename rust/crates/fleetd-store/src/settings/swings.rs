//! The swings are read from the ledger `settings history` already reads (`settings-changes.jsonl`, own and
//! sibling), row by row: a write whose value equals a value the key held earlier is a RETURN.
//! `land.queue.train_max` came back to 12 four times in a week and nobody could say why until the writer said so at
//! the next change.
//!
//! This is a NOTE, never a refusal (GUARD): closing a door must not wait. Three or more returns and the next write
//! prints them with who and why, and asks for the harm on the OTHER side (`--other-side TEXT`) and the number that
//! watches it (`--watches TEXT`); both store with the change. Fewer than three returns print nothing.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use super::changes_cache::{py_eq_fingerprint, words_added};
use super::products::Product;
use super::val::{self, Value};
use serde_json::Value as Json;

/// A key says so at three or more returns to an earlier value; fewer than three print nothing.
pub const MIN_RETURNS: usize = 3;

/// One return: the write that took the key back to a value it had held, with who wrote it and why.
#[derive(Clone, Debug)]
pub struct Swing {
    pub key: String,
    pub ts: String,
    pub product: String,
    pub op: String,
    pub from: String,
    pub to: String,
    pub who: String,
    pub why: String,
    /// The `ts` of the earlier change whose value this one returns to; "" when the ledger named none.
    pub was_ts: String,
    /// The `why` of that earlier change; "" when it named none.
    pub was_why: String,
}

impl Swing {
    /// The ledger's own shape, so a swing reads like the `settings history` row it came from.
    fn line(&self) -> String {
        format!("{}  {}  {} {}: {} -> {} by {}: {}", self.ts, self.product, self.op, self.key, self.from, self.to, self.who, self.why)
    }
}

pub(super) struct SwingRow {
    pub ts: String,
    pub product: String,
    pub project: Option<String>,
    pub op: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub span: Option<(PathBuf, u64, u32)>,
    pub who: Option<String>,
    pub why: String,
    pub was_fp: [u8; 32],
    pub new_fp: [u8; 32],
    pub words_added: Vec<String>,
    pub paused_end: bool,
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
    returns_of(rows, key.to_owned())
}

/// The returns of every key the two ledgers hold whose LATER write falls between `first` and `last`, oldest first: the one sweep [`returns`] runs for a single key, run over all of them at once.
///
/// A key's history is read whole, so a return is paired with the value it came back to wherever that value was last
/// held: the window bounds what is COUNTED, never what a key may remember.
pub fn returns_between(product: &Product, first: &str, last: &str) -> Vec<Swing> {
    let mut out = Vec::new();
    let ledgers = [product.changes_path()].into_iter().chain(product.other_changes_path());
    for path in ledgers {
        for (key, rows) in rows_by_key(&path) {
            for swing in returns_of(rows, key) {
                if swing.ts.as_str() >= first && swing.ts.as_str() <= last {
                    out.push(swing);
                }
            }
        }
    }
    out.sort_by(|a, b| a.ts.cmp(&b.ts));
    out
}

/// Whether a ledger row ENDS an exception rather than turning a decision back: `op` `lapse` is the gc loop's own `--until` deadline passing, and `ended_until` marks the revert that restores the value a hold put aside (`products_write`'s `mark`).
pub(super) fn paused_end(op: &str, has_ended_until: bool) -> bool {
    op == "lapse" || has_ended_until
}

/// One key's rows as returns: the write that took the key back to a value it had held, naming the change it undoes.
fn returns_of(mut rows: Vec<SwingRow>, key: String) -> Vec<Swing> {
    rows.sort_by(|a, b| a.ts.cmp(&b.ts));
    let mut out = Vec::new();
    // The values the key has held, older entries first: a write onto one of them is a return. Each holds the change that
    // last left the key at it, which is the decision this write turns back.
    let mut held: HashMap<[u8; 32], (String, String)> = HashMap::new();
    for row in rows {
        // A readback is what a dial's trial reads back, not a change of the key.
        if row.op == "readback" {
            continue;
        }
        // Ending an exception (`--until` passing) restores the value the hold put aside; it is not a turnback.
        if row.paused_end {
            continue;
        }
        // A non-change write (e.g. extending `--until` or `--pin` at the current value) did not swing away and come back.
        if row.was_fp == row.new_fp {
            held.insert(row.was_fp, (row.ts.clone(), row.why.clone()));
            continue;
        }
        let came_back = held.get(&row.new_fp).cloned();
        held.insert(row.was_fp, (row.ts.clone(), row.why.clone()));
        held.insert(row.new_fp, (row.ts.clone(), row.why.clone()));
        let Some((was_ts, was_why)) = came_back else { continue };
        let (from, to) = match (row.from, row.to) {
            (Some(f), Some(t)) => (f, t),
            _ => row
                .span
                .and_then(|(p, at, len)| super::changes_cache::read_repr_pair_at(&p, at, len))
                .unwrap_or_default(),
        };
        out.push(Swing {
            key: key.clone(),
            ts: row.ts,
            product: row.product,
            op: row.op,
            from,
            to,
            who: row.who.unwrap_or_default(),
            why: row.why,
            was_ts,
            was_why,
        });
    }
    out
}

/// Every key the ledger at `path` holds, with its rows oldest first. The cached read answers it by index; a ledger past
/// the cache's cap is read once, a line at a time, and grouped here (never once per key: that would stream it per key).
fn rows_by_key(path: &Path) -> BTreeMap<String, Vec<SwingRow>> {
    let mut out: BTreeMap<String, Vec<SwingRow>> = BTreeMap::new();
    match super::changes_cache::load(path) {
        Ok(super::changes_cache::LedgerRead::Cached(cached)) => {
            for (key, items) in &cached.change_rows_by_key {
                for row in items {
                    let Some(hist) = cached.history.get(row.history_idx) else { continue };
                    out.entry(key.clone()).or_default().push(SwingRow {
                        ts: hist.ts.clone(),
                        product: hist.product.clone().unwrap_or_default(),
                        project: row.project.clone(),
                        op: row.op.clone(),
                        who: row.who.clone(),
                        from: hist.change_from.clone(),
                        to: hist.change_to.clone(),
                        span: hist.change_from.is_none().then(|| (path.to_path_buf(), hist.line_at, hist.line_len)),
                        why: hist.why.clone(),
                        was_fp: row.was_fp,
                        new_fp: row.new_fp,
                        words_added: row.words_added.clone(),
                        paused_end: row.paused_end,
                    });
                }
            }
            return out;
        }
        Ok(super::changes_cache::LedgerRead::Absent) | Err(_) | Ok(super::changes_cache::LedgerRead::TooLarge) => {}
    }
    // fail-open-allow: a count is a count; a ledger that does not open adds nothing rather than refusing the reader
    let Ok(file) = fs::File::open(path) else {
        return out;
    };
    for line in fleetd_infra::lines::Lines::new(file, 0).text() {
        let Ok(line) = line else {
            return out;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(obj) = val::loads_strict(trimmed) else {
            continue;
        };
        let Some(key) = obj.get("key").and_then(Value::as_str) else { continue };
        let Some([was, new]) = obj.get("change").and_then(val::as_list) else { continue };
        let text = |field: &str| obj.get(field).and_then(Value::as_str).unwrap_or("").to_string();
        let mut why = text("why");
        if why.is_empty() {
            why = text("because");
        }
        out.entry(key.to_owned()).or_default().push(SwingRow {
            ts: text("ts"),
            product: text("product"),
            project: obj.get("project").and_then(Value::as_str).map(str::to_string),
            op: obj.get("op").or_else(|| obj.get("action")).and_then(Value::as_str).unwrap_or("").to_string(),
            from: Some(val::repr_py(was)),
            to: Some(val::repr_py(new)),
            span: None,
            who: obj.get("who").or_else(|| obj.get("by")).and_then(Value::as_str).map(str::to_string),
            why,
            was_fp: py_eq_fingerprint(was),
            new_fp: py_eq_fingerprint(new),
            words_added: words_added(was, new),
            paused_end: paused_end(
                obj.get("op").or_else(|| obj.get("action")).and_then(Value::as_str).unwrap_or(""),
                obj.get("ended_until").is_some(),
            ),
        });
    }
    out
}

/// The writes of `key` in one product's settings ledger, oldest first, for the host (`project` None) or one project: a refused write and a dial's reading back are none.
pub fn changes_of(ledger: &Path, product: &str, key: &str, project: Option<&str>) -> Vec<Json> {
    match super::changes_cache::load(ledger) {
        Ok(super::changes_cache::LedgerRead::Absent) | Err(_) => return Vec::new(),
        Ok(super::changes_cache::LedgerRead::Cached(cached)) => {
            let Some(items) = cached.change_rows_by_key.get(key) else {
                return Vec::new();
            };
            let spans: Vec<(u64, u32)> = items
                .iter()
                .filter(|row| row.changes_of_eligible && row.project.as_deref() == project)
                .filter_map(|row| {
                    let hist = cached.history.get(row.history_idx)?;
                    if hist.product.as_deref().is_none_or(|p| p.is_empty() || p == product) {
                        Some((hist.line_at, hist.line_len))
                    } else {
                        None
                    }
                })
                .collect();
            if spans.is_empty() {
                return Vec::new();
            }
            let mut opts = fs::OpenOptions::new();
            opts.read(true);
            // fail-open-allow: a history that does not open offers no earlier value; the write and the form work as before
            let Ok(file) = fleetd_infra::fs::open_no_follow(ledger, &mut opts, true) else {
                return Vec::new();
            };
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(spans.len());
            for (at, len) in spans {
                let Some(raw) = super::changes_cache::read_line_span(&file, at, len) else {
                    continue;
                };
                let Ok(text) = std::str::from_utf8(&raw) else {
                    continue;
                };
                let Ok(row) = serde_json::from_str::<Json>(text.trim()) else {
                    continue;
                };
                if row.get("change").and_then(Json::as_array).is_some_and(|c| c.len() == 2) {
                    out.push(row);
                }
            }
            return out;
        }
        Ok(super::changes_cache::LedgerRead::TooLarge) => {}
    }
    // fail-open-allow: a history that does not open offers no earlier value; the write and the form work as before
    let Ok(file) = fs::File::open(ledger) else { return Vec::new() };
    let text = |row: &Json, field: &str| row.get(field).and_then(Json::as_str).unwrap_or("").to_owned();
    let mut out = Vec::new();
    let _ = fleetd_infra::lines::Lines::new(file, 0).for_each(|line| {
        if line.over_long {
            return;
        }
        let Ok(raw) = std::str::from_utf8(line.bytes()) else {
            return;
        };
        if !raw.contains(key) {
            return;
        }
        let Ok(row) = serde_json::from_str::<Json>(raw) else {
            return;
        };
        if text(&row, "key") == key
            && matches!(text(&row, "phase").as_str(), "" | "intent")
            && text(&row, "op") != "readback"
            && text(&row, "action") != "readback"
            && row.get("project").and_then(Json::as_str) == project
            && [String::new(), product.to_owned()].contains(&text(&row, "product"))
            && row.get("change").and_then(Json::as_array).is_some_and(|change| change.len() == 2)
        {
            out.push(row);
        }
    });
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
        out.push(format!("    {}", swing.line()));
    }
    out.push(
        "  what does the other side lose? name it with --other-side TEXT and the number that watches it with \
         --watches TEXT; the row stores both. A note: it never waits on the write, and an unanswered ask still writes."
            .to_string(),
    );
    out
}

/// How long ago a value may have left and still be named on the write that puts it back: the last 30 days.
const TURNED_BACK_WINDOW_SECS: f64 = 30.0 * 86_400.0;

pub fn stood_before(rows: &[Json], default: &Json, subject: &str, holds: impl Fn(&Json) -> bool) -> Option<String> {
    let side = |row: &Json, at: usize| {
        let value = &row["change"][at];
        holds(if value.is_null() { default } else { value })
    };
    let text = |row: &Json, field: &str, old: &str| {
        row.get(field)
            .and_then(Json::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| row.get(old).and_then(Json::as_str).filter(|s| !s.is_empty()))
            .unwrap_or("")
            .replace('\n', " ")
    };
    // The newest row that took it away or brought it: it left there, or it stands since.
    let last = rows.iter().rposition(|row| side(row, 0) != side(row, 1))?;
    let row = &rows[last];
    let (span, verb) = if side(row, 1) {
        (format!("stands since {}", text(row, "ts", "ts")), "set")
    } else {
        let to = text(row, "ts", "ts");
        if fleetd_infra::settings_until::parse_until_str(&to).is_some_and(|at| Product::now_secs() - at > TURNED_BACK_WINDOW_SECS) {
            return None;
        }
        let came = rows[..last].iter().rev().find(|row| side(row, 0) != side(row, 1)).filter(|row| side(row, 1));
        let span = came.map_or_else(|| format!("stood until {to}"), |came| format!("stood {} to {to}", text(came, "ts", "ts")));
        (span, "left")
    };
    let why = text(row, "why", "because");
    Some(format!("  stood before: {subject} {span}, {verb} by {}: {why}", text(row, "who", "by")))
}

/// Every row of `path` for `key` that carries a `change` pair, as `(ts, row)`. A row is read one line at a time
/// (`fleetd_infra::lines`), never the ledger whole, and filtered to `key` before retaining: a 64 MiB ledger answering
/// one key holds only that key's rows (the tooth `history_lines` carries). Every product's row in the ledger reads, as
/// `history_lines` reads them: the row names the store that recorded it.
pub(super) fn read_rows(path: &Path, key: &str) -> Vec<SwingRow> {
    match super::changes_cache::load(path) {
        Ok(super::changes_cache::LedgerRead::Cached(cached)) => {
            let mut out = Vec::new();
            if let Some(items) = cached.change_rows_by_key.get(key) {
                for row in items {
                    let Some(hist) = cached.history.get(row.history_idx) else {
                        continue;
                    };
                    out.push(SwingRow {
                        ts: hist.ts.clone(),
                        product: hist.product.clone().unwrap_or_default(),
                        project: row.project.clone(),
                        op: row.op.clone(),
                        from: hist.change_from.clone(),
                        to: hist.change_to.clone(),
                        span: hist.change_from.is_none().then(|| (path.to_path_buf(), hist.line_at, hist.line_len)),
                        who: row.who.clone(),
                        why: hist.why.clone(),
                        was_fp: row.was_fp,
                        new_fp: row.new_fp,
                        words_added: row.words_added.clone(),
                        paused_end: row.paused_end,
                    });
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
        let Some([was, new]) = obj.get("change").and_then(val::as_list) else {
            continue;
        };
        let op = obj
            .get("op")
            .or_else(|| obj.get("action"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let text = |field: &str| obj.get(field).and_then(Value::as_str).unwrap_or("").to_string();
        let who = obj
            .get("who")
            .or_else(|| obj.get("by"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut why = text("why");
        if why.is_empty() {
            why = text("because");
        }
        out.push(SwingRow {
            ts: text("ts"),
            product: text("product"),
            project: obj.get("project").and_then(Value::as_str).map(str::to_string),
            from: Some(val::repr_py(was)),
            to: Some(val::repr_py(new)),
            span: None,
            who,
            why,
            was_fp: py_eq_fingerprint(was),
            new_fp: py_eq_fingerprint(new),
            words_added: words_added(was, new),
            paused_end: paused_end(op.as_str(), obj.get("ended_until").is_some()),
            op,
        });
    }
    out
}