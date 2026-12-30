
use crate::record::{closed, f, s, Row};
use crate::{close_proposal, duetruth, legacy};
use serde_json::Value;

/// A row's own clock and ending, read once.
pub struct Facts {
    /// The row is native (it carries `state`), not a routed record.
    pub native: bool,
    /// When the row was filed: the native `created`, the routed record's filing, or 0.0 for neither.
    pub created: f64,
    /// When a wrong end was reopened, if it was.
    pub reopened_at: Option<f64>,
    /// How it ended, when it ended at all.
    pub end: Option<End>,
}

/// How a row ended and who ended it.
pub struct End {
    /// The close instant: the native close's stamp, the routed record's end.
    pub at: f64,
    /// Trimmed who ended it, empty where no name is carried.
    pub by: String,
    /// A native row ended `done` rather than retired.
    pub done: bool,
    /// The native record's own self-close marker is present.
    pub self_close: bool,
    pub expert_close: bool,
}

/// What a closed row's provisional close waits for at `now`, or nothing where no provisional close stands.
pub enum Look {
    /// The look is ready: the close may go.
    Ready,
    /// The look is owed and its event has not arrived.
    WaitingForEvent,
}

/// Read one row's clock and ending, as `closed` reads whether an ending is read at all.
pub fn facts(row: &Row) -> Facts {
    let native = !s(row, "state").is_empty();
    let created = if native { f(row, "created") } else { legacy::filed(row) }.unwrap_or(0.0);
    let reopened_at = row
        .get("reopened_wrong_end")
        .and_then(|r| r.get("at"))
        .and_then(Value::as_f64);
    let end = closed(row).then(|| {
        let at = if native { duetruth::closed_at(row) } else { legacy::ended(row) }.unwrap_or(0.0);
        let by = if native {
            row.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str).unwrap_or("").trim().to_owned()
        } else {
            s(row, "closed_by").trim().to_owned()
        };
        let marker = |key: &str| row.get("closed").and_then(|c| c.get(key)).is_some_and(|v| !v.is_null());
        End {
            at,
            by,
            done: if native { s(row, "state") == "done" } else { s(row, "status") == "closed" },
            self_close: native && marker("self_close"),
            expert_close: native && marker("expert_confirm"),
        }
    });
    Facts { native, created, reopened_at, end }
}

/// What a closed row's provisional close waits for at `now`, in the reading both pages make of it.
pub fn look(row: &Row, now: f64) -> Option<Look> {
    if !close_proposal::provisional_look_owed_at(row, now) {
        return None;
    }
    Some(if close_proposal::look_event_ready(row) { Look::Ready } else { Look::WaitingForEvent })
}

/// The row's standing close proposal, once the caller has read that one stands (`close_proposal::proposal_stands`,
/// read once per row by both pages): its own `at` stamp — the filing when it carries none — and whether the close is
/// look-first for `owners`.
pub fn standing_proposal(row: &Row, stands: bool, owners: &[String], created: f64) -> Option<(f64, bool)> {
    if !stands {
        return None;
    }
    let proposal = row.get("close_proposal").and_then(Value::as_object)?;
    let at = proposal.get("at").and_then(Value::as_f64).unwrap_or(created);
    Some((at, close_proposal::is_look_first_proposal(row, owners)))
}