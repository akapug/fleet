//! NNUTS: no separate "use" counter and no new event kind. The count composes from the append-only ledger
//! history ([`Record::history`], record.rs:327): a "distinct successful use" is one substantive ledger event
//! on the row — observed, claim, handoff, update or place. add and comment are lifecycle, not use; a refresh or
//! health poll does not exist as an event kind, so there is nothing to ignore. "Active days" are the distinct
//! UTC days (`fleetd_infra::ledger_resume::utc_day`) on which the row took a substantive event. Both
//! thresholds read from settings (`tasks.work_uses_threshold`, `tasks.work_days_threshold`), as the intent
//! default does (`tasks.work_default`).

use serde_json::{json, Map, Value};

use crate::record::{Record, Row};

/// The ledger event kinds that count as one distinct successful use of a work artifact. `add` and
/// `comment` are lifecycle (a row is filed and annotated, not used); `close` ends the row and is not a use;
/// `handoff`/`claim`/`place` are custody moves that read as substantive use here because they record a seat
/// actually holding and working the row; `update` is a change landed on the row; `observed` is a check that
/// landed on the row. No refresh/health/poll event kind exists on a row, so nothing is ignored.
const USE_KINDS: [&str; 5] = ["observed", "claim", "handoff", "update", "place"];

/// Whether a ledger event kind reads as one distinct successful use.
pub fn is_use(ev: &str) -> bool {
    USE_KINDS.contains(&ev)
}

/// The reuse reading of a work row row: (distinct successful uses, distinct active days). An unreadable
/// history is UNKNOWN (Err), never a zero count — a work row whose history did not read is not "unused".
pub fn reuse_of(record: &Record, id: &str) -> Result<(u64, u64), String> {
    let history = record.history(id)?;
    let mut uses: u64 = 0;
    let mut days: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
    for row in &history {
        let ev = row.get("ev").and_then(Value::as_str).unwrap_or("");
        if !is_use(ev) {
            continue;
        }
        uses += 1;
        if let Some(at) = row.get("at").and_then(Value::as_f64) {
            days.insert(fleetd_infra::ledger_resume::utc_day(at));
        }
    }
    Ok((uses, days.len() as u64))
}

/// Whether the row owes a verdict now: a work artifact whose reuse crosses either threshold. A row that
/// is not a work row, is already closed, or already carries the signal owes nothing. A history that does not
/// read is UNKNOWN: the caller refuses rather than treating an unread row as clean.
pub fn owes_verdict(record: &Record, id: &str) -> Result<bool, String> {
    let Some(row) = record.get(id) else { return Ok(false) };
    if row.get("intent").and_then(Value::as_str) != Some("work") {
        return Ok(false);
    }
    if crate::record::closed(row) {
        return Ok(false);
    }
    if row.get("verdict_due").is_some() {
        return Ok(false);
    }
    let (uses, days) = reuse_of(record, id)?;
    let st = &record.settings;
    Ok(uses >= st.work_uses_threshold || days >= st.work_days_threshold)
}

/// The signal a work row row owes once its reuse crosses a threshold. Recorded on the row as `verdict_due`
/// exactly once (idempotent: a row that already carries it is not re-stamped), naming the counts that
/// crossed it so the reader sees why the verdict is owed.
pub fn stamp_verdict_due(record: &mut Record, id: &str, by: &str, now: f64) -> Result<bool, String> {
    let Some(current) = record.get(id).cloned() else { return Ok(false) };
    if current.get("intent").and_then(Value::as_str) != Some("work") {
        return Ok(false);
    }
    if crate::record::closed(&current) || current.get("verdict_due").is_some() {
        return Ok(false);
    }
    if !owes_verdict(record, id)? {
        return Ok(false);
    }
    let (uses, days) = reuse_of(record, id)?;
    let st = &record.settings;
    let uses_crossed = uses >= st.work_uses_threshold;
    let days_crossed = days >= st.work_days_threshold;
    if !uses_crossed && !days_crossed {
        return Ok(false);
    }
    let reason = if uses_crossed && days_crossed {
        format!("{uses} uses and {days} days")
    } else if uses_crossed {
        format!("{uses} uses")
    } else {
        format!("{days} days")
    };
    let mut row = current.clone();
    row.insert(
        "verdict_due".into(),
        json!({"uses": uses, "days": days, "by": by, "at": now, "reason": reason}),
    );
    record.publish(row, crate::record::Expect::Row(&current))?;
    Ok(true)
}

/// Whether a row's close carries a SCALE verdict: the codex amendment's "closing with verdict=SCALE opens
/// exactly one linked task". The verdict is the row's `verdict` word (verbs.rs:328 verdict_of), whose first
/// member is what it learned; a SCALE verdict is one whose learned text names scale, or the row's own
/// `intent` reads scale. A work row closes on its verdict, never on product credit (close.rs:130).
pub fn closes_scale(row: &Row) -> bool {
    if row.get("intent").and_then(Value::as_str) == Some("scale") {
        return true;
    }
    row.get("verdict")
        .and_then(Value::as_object)
        .and_then(|v| v.get("learned"))
        .and_then(Value::as_str)
        .map(|learned| learned.to_lowercase().contains("scale"))
        .unwrap_or(false)
}

/// The linked task a SCALE close opens: exactly one, linked to the work row row by `parent` (the existing
/// linked-child mechanism, verbs.rs:1825 open_children walks `parent`/`continues`). It opens the child and
/// returns its id; the caller records the `scale_task` link on the row it is about to publish, so the link
/// and the close land in one write and a repeat close opens no second task.
pub fn open_scale_task(record: &mut Record, id: &str, current: &Row, by: &str, now: f64) -> Result<Option<String>, String> {
    if !closes_scale(current) {
        return Ok(None);
    }
    // The row stands as it stands: a close settles it to done before this runs, and the linked task is the
    // close's own consequence, so the row's state does not hold it back. Idempotence is the `scale_task`
    // link the caller writes, not the row's state.
    let parent_title = current.get("title").and_then(Value::as_str).unwrap_or("");
    let top = record
        .ids()
        .filter_map(|rid| rid.strip_prefix("task/").and_then(|n| n.parse::<u64>().ok()))
        .max()
        .unwrap_or(0);
    let child_id = format!("task/{}", top + 1);
    let mut child: Row = Map::new();
    child.insert("id".into(), Value::from(child_id.clone()));
    child.insert("kind".into(), Value::from("task"));
    child.insert("state".into(), Value::from("open"));
    child.insert("title".into(), Value::from(format!("SCALE {parent_title}")));
    child.insert("next".into(), Value::from("scale the work artifact to every install"));
    child.insert("parent".into(), Value::from(id));
    child.insert("intent".into(), Value::from("scale"));
    crate::verbs::stamp(&mut child, "add", by, Value::Null, now);
    record.publish(child, crate::record::Expect::Absent)?;
    Ok(Some(child_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use serde_json::json;

    #[test]
    fn use_kinds_exclude_lifecycle() {
        assert!(is_use("observed") && is_use("claim") && is_use("handoff") && is_use("update") && is_use("place"));
        assert!(!is_use("add") && !is_use("comment") && !is_use("close"));
    }

    /// A private state root for this test, short enough for a socket path.
    fn scratch_root() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::var_os("TASKS_TEST_TMP").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
        let root = base.join(format!("g5vd-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// The reuse reading composes from the row's own history: a substantive event counts as one use and
    /// contributes its UTC day, and a lifecycle write (add, comment) counts as neither. A work row whose uses
    /// cross the threshold owes a verdict; one under it owes none.
    #[test]
    fn reuse_reads_the_history_and_owes_a_verdict_at_the_threshold() {
        let root = scratch_root();
        let Value::Object(set) = json!({"tasks.work_uses_threshold": 2, "tasks.work_days_threshold": 1000}) else { unreachable!() };
        let mut record = Record::open(&root, Settings::from_values(&set).unwrap()).unwrap();
        let now = crate::clock::now();
        let mut work_row: Row = Map::new();
        work_row.insert("id".into(), Value::from("task/7"));
        work_row.insert("kind".into(), Value::from("task"));
        work_row.insert("state".into(), Value::from("open"));
        work_row.insert("intent".into(), Value::from("work"));
        work_row.insert("title".into(), Value::from("work the artifact"));
        crate::verbs::stamp(&mut work_row, "add", "seat-a", Value::Null, now);
        record.publish(work_row, crate::record::Expect::Absent).unwrap();
        // One use under the threshold: owes nothing.
        let cur = record.get("task/7").cloned().unwrap();
        let mut row = cur.clone();
        crate::verbs::stamp(&mut row, "observed", "seat-a", Value::from("checked"), now);
        record.publish(row, crate::record::Expect::Row(&cur)).unwrap();
        assert_eq!(reuse_of(&record, "task/7").unwrap(), (1, 1));
        assert!(!owes_verdict(&record, "task/7").unwrap());
        // A second use crosses the threshold: the work row owes a verdict.
        let cur = record.get("task/7").cloned().unwrap();
        let mut row = cur.clone();
        crate::verbs::stamp(&mut row, "observed", "seat-a", Value::from("checked again"), now);
        record.publish(row, crate::record::Expect::Row(&cur)).unwrap();
        assert_eq!(reuse_of(&record, "task/7").unwrap(), (2, 1));
        assert!(owes_verdict(&record, "task/7").unwrap());
    }
}