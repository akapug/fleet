//! Task-side `Follow.stamp` and after-land `go_live` / `landed` stamping (gen3 `fleetd/follow.py:Follow.stamp`
//! and `land/landed.py`: `row_for`, `stamp`, `write`, `room_of`).
//!
//! A row that declares `go_live` receives a `landed` record keyed by its landed SHA — in the native follow
//! record (`Record::publish` under the custody fence) or in the legacy routed ledger it lives in
//! (`Tasks::legacy_amend` under that ledger's lock), following the exact `legacy::pick` tie-break so a land
//! and `fab task show` never disagree. A row declaring no `go_live` step writes nothing.

use crate::clock::now;
use crate::legacy::{self, Home};
use crate::record::{closed, s, Expect, Record, Row};
use crate::settings::Settings;
use crate::union::Paths;
use crate::Tasks;
use serde_json::{json, Value};

/// Outcome of attempting to attach a land record (`landed`) to a task row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LandStampOutcome {
    /// The row declares no `go_live` step: nothing was written (a land owes a seen-working check only when declared).
    NoGoLive { id: String, why: String },
    /// The row declares `go_live` and now carries the `landed` record (`wrote == false` when the same SHA was already stamped).
    Stamped {
        id: String,
        wrote: bool,
        go_live: String,
        room: Option<String>,
        owner: Option<String>,
    },
}

fn trimmed_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// Non-empty trimmed `go_live` step declared on `row`, if any.
pub fn go_live_declared(row: &Row) -> Option<String> {
    trimmed_str(row.get("go_live")).map(str::to_owned)
}

fn slug(raw: &str) -> String {
    let (mut out, mut dash) = (String::with_capacity(raw.len()), false);
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !out.is_empty() && !dash {
            out.push('-');
            dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() { "local" } else { trimmed }.to_owned()
}

/// Task room name for an addressed go-live notice (gen3 `land/landed.py:room_of`): `<slug(project or "local")>-<N>`,
/// or `None` for `goal/*` or non-numeric tails.
pub fn room_of(row: &Row, tid: &str) -> Option<String> {
    let (prefix, tail) = tid.split_once('/')?;
    if prefix == "goal" || tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!("{}-{tail}", slug(trimmed_str(row.get("project")).unwrap_or("local"))))
}

fn same_landed_sha(was: Option<&Value>, value: &Value) -> bool {
    let (Some(w), Some(v)) = (was.and_then(Value::as_object), value.as_object()) else { return false };
    v.get("sha")
        .and_then(Value::as_str)
        .is_some_and(|sha| !sha.is_empty() && w.get("sha").and_then(Value::as_str) == Some(sha))
}

/// Append `id`'s native follow record with one field set to `value` under the caller's held lock
/// (gen3 `fleetd/follow.py:Follow.stamp`).
///
/// Idempotent: a field already equal to `value`, or a `landed` record with the same non-empty `sha`,
/// writes zero bytes and returns `(existing_row, false)`.
pub fn record_stamp(
    record: &mut Record,
    id: &str,
    field: &str,
    value: Value,
    by: &str,
    at: f64,
) -> Result<(Row, bool), String> {
    let Some(prev) = record.get(id).cloned() else {
        return Err(format!("no follow-through record {id}"));
    };
    let was = prev.get(field);
    if was == Some(&value) || (field == "landed" && same_landed_sha(was, &value)) {
        return Ok((prev, false));
    }
    let mut new = prev.clone();
    new.insert(field.to_owned(), value);
    new.insert("touched".into(), Value::from(at));
    let rev = prev.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1;
    new.insert("rev".into(), Value::from(rev));
    crate::verbs::stamp(&mut new, field, by, Value::Null, at);
    let written = record.publish(new, Expect::Row(&prev))?;
    Ok((written, true))
}

impl Tasks {
    /// Public write door for stamping a single field onto a native follow record under its lock and custody fence
    /// (gen3 `Follow.stamp`).
    pub fn stamp(&self, id: &str, field: &str, value: Value, by: &str) -> Result<(Row, bool), String> {
        let at = now();
        self.with_record(|r| r.locked(|r| record_stamp(r, id, field, value, by, at)))
    }

    /// Resolve `id` across the native follow record and routed legacy task union (`legacy::pick`), check whether
    /// it declares a `go_live` step, and if so stamp `rec` as its `landed` fact in the record where it lives
    /// (gen3 `land/landed.py`: `row_for` + `go_live` gate + `stamp`/`write`).
    pub fn stamp_landed(&self, id: &str, mut rec: Value, by: &str) -> Result<LandStampOutcome, String> {
        let native = self.with_record(|r| {
            r.refresh()?;
            Ok(r.get(id).cloned())
        })?;
        let (row, legacy_ctx) = if native.as_ref().is_some_and(|n| !closed(n)) {
            (native.expect("live native checked above"), None)
        } else {
            let st = Settings::load(&self.root)?;
            let rows = self.union_rows(&st)?;
            let legacy_row = rows.get(id).cloned();
            match legacy::pick(native.as_ref(), legacy_row.as_ref()) {
                Home::Native => (native.expect("native picked"), None),
                Home::Legacy => (legacy_row.expect("legacy picked"), Some((st, rows))),
                Home::Absent => return Err(format!("{id} is in neither the native follow record nor the routed task union")),
            }
        };

        let Some(declared) = go_live_declared(&row) else {
            return Ok(LandStampOutcome::NoGoLive { id: id.to_owned(), why: format!("{id} declares no go-live step") });
        };

        if let Some(obj) = rec.as_object_mut() {
            if trimmed_str(obj.get("go_live")).is_none() {
                obj.insert("go_live".into(), Value::from(declared.clone()));
            }
        }
        let owner = trimmed_str(rec.get("owner"))
            .map(str::to_owned)
            .or_else(|| {
                let o = s(&row, "owner").trim();
                (!o.is_empty()).then(|| o.to_owned())
            });
        let room = room_of(&row, id);
        let at = now();

        let wrote = match legacy_ctx {
            None => self.stamp(id, "landed", rec, by)?.1,
            Some((st, rows)) => {
                let paths = Paths::of(&st)?;
                let (ledger_path, rid) = legacy::home(&rows, &paths, id)?;
                self.legacy_amend(&st, &ledger_path, &rid, |prev| {
                    if same_landed_sha(prev.get("landed"), &rec) {
                        return Ok(None);
                    }
                    let mut next = prev.clone();
                    next.insert("landed".into(), rec.clone());
                    next.insert("last_updated".into(), json!(at));
                    next.insert("read_root".into(), Value::from(legacy::read_root(prev)));
                    Ok(Some(next))
                })?
            }
        };

        Ok(LandStampOutcome::Stamped { id: id.to_owned(), wrote, go_live: declared, room, owner })
    }
}
