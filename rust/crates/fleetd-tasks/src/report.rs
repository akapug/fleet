//! `fab task report --producer --cause REF --event-id ID --priority P --project NAME ... -- TITLE...` (gen3
//! fleetd/taskverbs.py `parsed`'s report arm and `_report`, run as fleetd/ownerops.py runs it with no custody store
//! bound): a producer's event, atomic with its replay evidence on the native row. The first event of a cause files new
//! work (its act, clock and owner checked as `add` checks them, its id minted past the routed union); a later event of an
//! open cause in the same identity scope and project is counted onto that row, lifting its rank, never lowering it. The
//! same event id with the same request is a replay; with another request it is refused.

use crate::record::{closed, s, Expect, Record};
use crate::text::field;
use crate::union::Rows;
use crate::verbs::{admit, said, stamp, task_number, Say};
use crate::Caller;
use fleetd_infra::duty::Roster;
use fleetd_infra::pyjson;
use serde_json::{json, Map, Value};
use std::sync::Arc;

const OPTS: [crate::argv::Opt; 12] = {
    use crate::argv::Opt;
    [
        Opt("--producer", "producer", false, true),
        Opt("--cause", "cause", true, true),
        Opt("--event-id", "event_id", true, true),
        Opt("--priority", "priority", true, true),
        Opt("--project", "project", true, true),
        Opt("--note", "note", true, false),
        Opt("--kind", "kind", true, false),
        Opt("--owner", "owner", true, false),
        Opt("--act", "next", true, false),
        Opt("--due", "due", true, false),
        Opt("--recheck", "recheck", true, false),
        Opt("--ref", "ref", true, false),
    ]
};

/// `json.dumps(value, separators=(",", ":"))` (ensure_ascii; a serde map's keys come sorted).
fn compact(value: &Value) -> String {
    pyjson::loads(&value.to_string()).map(|v| pyjson::dumps(&v)).unwrap_or_default()
}

pub(crate) fn command(
    record: &mut Record,
    mut say: Say,
    args: &[String],
    caller: &Caller,
    roster: &dyn Roster,
    union: Option<&Result<Arc<Rows>, String>>,
) -> Say {
    match report(record, args, caller, roster, union) {
        Ok((message, true)) => say.out(&message),
        Ok((message, false)) => say.out(&said("fab task report", &message)),
        Err(why) => return say.fail(2, &format!("fab task report: {why}")),
    }
    say
}

/// (message, changed) or the refusal.
fn report(
    record: &mut Record,
    args: &[String],
    caller: &Caller,
    roster: &dyn Roster,
    union: Option<&Result<Arc<Rows>, String>>,
) -> Result<(String, bool), String> {
    let parsed = crate::argv::parse_titled(args, &OPTS, &["ref"])?;
    let text = |k: &str| parsed.opts.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let mut got = Map::new();
    // gen3's `got`, argparse's namespace, which the replay digest is taken over.
    for dest in OPTS.iter().map(|o| o.1) {
        let value = match dest {
            "producer" => Value::Bool(true),
            "ref" => parsed.opts.get("ref").cloned().unwrap_or(json!([])),
            "note" | "kind" | "owner" => Value::from(text(dest)),
            _ => parsed.opts.get(dest).cloned().unwrap_or(Value::Null),
        };
        got.insert(dest.into(), value);
    }
    got.insert("title".into(), Value::from(parsed.text.join(" ")));
    got.insert("verb".into(), Value::from("report"));
    let ranks = record.settings.priorities.clone();
    let priority = text("priority");
    if !ranks.contains(&priority) {
        return Err(format!("--priority is one of {}", ranks.join(", ")));
    }
    if ["cause", "event_id", "project"].iter().any(|k| text(k).trim().is_empty()) || got["title"].as_str().unwrap_or("").trim().is_empty() {
        return Err("a producer report needs nonempty cause, event id, project and title".into());
    }
    let Some(by) = caller.name else {
        return Err("author UNKNOWN — no seat key was proved on this call. Nothing was written".into());
    };
    let (cause, project) = (text("cause"), text("project"));
    let scope = caller.project_id.map_or(Value::Null, Value::from);
    let key = compact(&json!([scope, caller.principal_id, project, text("event_id")]));
    let digest = fleetd_infra::crypto::sha256_hex(compact(&Value::Object(got)).as_bytes());
    let now = crate::clock::now();
    record.locked(|r| {
        if let Some((id, request)) = r.report(&key) {
            if request != digest {
                return Err("event id already names a different report request".into());
            }
            return Ok((format!("replayed {id}"), false));
        }
        let existing = r.records().find(|row| s(row, "kind") == "task" && !closed(row) && s(row, "cause") == cause
            && s(row, "project") == project && row.get("scope").unwrap_or(&Value::Null) == &scope).cloned();
        let (mut row, outcome, event) = match &existing {
            Some(open) => {
                let mut row = open.clone();
                let held = ranks.iter().position(|p| p == s(&row, "priority"));
                let reported = ranks.iter().position(|p| *p == priority);
                if held.is_none_or(|h| reported.is_some_and(|n| n < h)) {
                    row.insert("priority".into(), Value::from(priority.as_str()));
                }
                (row, "counted on ", "report-count")
            }
            None => {
                let mut fields = Map::new();
                for (k, v) in [("title", "title"), ("next", "next"), ("due", "due"), ("recheck", "recheck"), ("priority", "priority")] {
                    if let Some(value) = parsed_field(&parsed.opts, v, &parsed.text) {
                        fields.insert(k.into(), value);
                    }
                }
                fields.insert("owner".into(), Value::from(field(&text("owner"))));
                let mut row = admit(r, "task", &fields, by, now, roster)?;
                // gen3 K9: minted past every id the native record and the routed union hold; an unread union mints nothing.
                let past = match union {
                    Some(Err(why)) => return Err(format!("the canonical task fold is UNKNOWN: {why}; a new task id cannot be minted on a guess. Re-read with `fleet q tasks`, or name the row's id explicitly")),
                    Some(Ok(rows)) => rows.rows.keys().filter_map(|id| task_number(id)).max().unwrap_or(0),
                    None => 0,
                };
                let top = r.ids().filter_map(|id| task_number(id)).max().unwrap_or(0).max(past);
                row.insert("id".into(), Value::from(format!("task/{}", top + 1)));
                let mut refs = vec![cause.clone()];
                for r in parsed.opts.get("ref").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                    if !refs.iter().any(|have| have == r) {
                        refs.push(r.to_owned());
                    }
                }
                for (k, v) in [("cause", Value::from(cause.as_str())), ("project", Value::from(project.as_str())), ("scope", scope.clone()),
                    ("refs", json!(refs)), ("report_kind", Value::from(text("kind")))] {
                    row.insert(k.into(), v);
                }
                (row, "filed ", "report-add")
            }
        };
        row.insert("report_event".into(), json!({"key": key, "request": digest}));
        let occurrences = row.get("occurrences").and_then(Value::as_i64).unwrap_or(0) + 1;
        row.insert("occurrences".into(), Value::from(occurrences));
        let note = text("note");
        if !note.is_empty() {
            let mut comments = row.get("comments").and_then(Value::as_array).cloned().unwrap_or_default();
            comments.push(json!({"by": by, "text": note, "event_id": text("event_id"), "at": now}));
            row.insert("comments".into(), Value::Array(comments));
        }
        // gen3 _publish: a count is a revision; a filing is the row's first; only a filing touches the clock.
        let rev = row.get("rev").and_then(Value::as_i64).unwrap_or(0) + i64::from(event != "report-add");
        stamp(&mut row, event, by, if note.is_empty() { Value::Null } else { Value::from(note.as_str()) }, now);
        row.insert("rev".into(), Value::from(rev));
        if event == "report-add" {
            row.insert("touched".into(), Value::from(now));
        }
        let id = s(&row, "id").to_owned();
        r.publish(row, existing.as_ref().map_or(Expect::Absent, Expect::Row))?;
        Ok((format!("{outcome}{id}"), true))
    })
}

/// A field `admit` reads, from what the report parsed.
fn parsed_field(opts: &Map<String, Value>, dest: &str, title: &[String]) -> Option<Value> {
    if dest == "title" {
        return Some(Value::from(title.join(" ")));
    }
    opts.get(dest).filter(|v| !v.is_null()).cloned()
}
