
use serde_json::Map;

pub type FoldAnswer = (Option<Map<String, serde_json::Value>>, Option<String>);

pub trait TaskSource {
    /// The routed legacy task rows, or why they could not be read.
    fn read(&self) -> FoldAnswer;
    /// The native successor rows, or why they could not be read; `None` when no native source is bound.
    fn native(&self) -> Option<FoldAnswer> {
        None
    }
}

/// `read_tasks()`: `(rows, None)` or `(None, why)`. Never an empty ledger by default: a fold that raised, a fold
/// that answered nothing, an unreadable native record, and no binding at all are each a NAMED reason.
pub fn read_tasks(source: Option<&dyn TaskSource>) -> FoldAnswer {
    let Some(source) = source else {
        return (None, Some("no task ledger is bound (the resident binds its task fold through the task source)".to_owned()));
    };
    let (rows, why) = source.read();
    let native = source.native();
    if why.is_some() || rows.is_none() {
        return (None, Some(why.unwrap_or_else(|| "the task fold answered nothing".to_owned())));
    }
    let native_rows = match native {
        None => None,
        Some((rows, native_why)) => {
            if native_why.is_some() || rows.is_none() {
                // A missing native successor must never be inferred from an unreadable record.
                return (None, Some(native_why.unwrap_or_else(|| "the native task record answered no rows".to_owned())));
            }
            rows
        }
    };
    // The union: a native successor replaces an old same-id row. The full merge (continued_as, placement) is
    // queue_pull's one copy and is not duplicated here; this read keeps each old row the native record does not name.
    let mut merged = rows.unwrap_or_default();
    if let Some(native_rows) = native_rows {
        for (id, row) in native_rows {
            merged.insert(id, row);
        }
    }
    (Some(merged), None)
}
