
use crate::record::{closed, s, Expect, Record, Row};
use crate::text::field;
use crate::union::Rows;
use crate::verbs::{admit, said, stamp, task_number, Say};
use crate::{Caller, Tasks};
use fleetd_infra::duty::Roster;
use fleetd_infra::pyjson;
use serde_json::{json, Map, Value};
use std::sync::Arc;

pub(crate) const OPTS: [crate::argv::Opt; 13] = {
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
        Opt("--intent", "intent", true, false),
    ]
};

/// `json.dumps(value, separators=(",", ":"))` (ensure_ascii; a serde map's keys come sorted).
fn compact(value: &Value) -> String {
    pyjson::loads(&value.to_string()).map(|v| pyjson::dumps(&v)).unwrap_or_default()
}

pub(crate) fn command(
    t: &Tasks,
    record: &mut Record,
    mut say: Say,
    args: &[String],
    caller: &Caller,
    roster: &dyn Roster,
    union: Option<&Result<Arc<Rows>, String>>,
) -> Say {
    match report(record, args, caller, roster, union) {
        Ok((message, changed, tell)) => {
            if changed {
                say.out(&message);
            } else {
                say.out(&said("fab task report", &message));
            }
            // The owner's DM leaves after the record's own lock is released (report's `locked` has returned);
            // a chat that cannot take it never unfiles the row — the line says so, as a handoff's does.
            if let Some((owner, text)) = tell {
                say.out(&format!(
                    "  {}",
                    crate::handoff::post_with(t, &owner, &text)
                ));
            }
        }
        Err(why) => return say.fail(2, &format!("fab task report: {why}")),
    }
    say
}

/// (message, changed, tell): `tell` is the (owner, DM text) a new filing owes its owner, posted once the record's
/// own lock is released.
type Answer = (String, bool, Option<(String, String)>);

/// `Answer` or the refusal.
/// native-only: a report's open episode, which the door files natively
fn report(
    record: &mut Record,
    args: &[String],
    caller: &Caller,
    roster: &dyn Roster,
    union: Option<&Result<Arc<Rows>, String>>,
) -> Result<Answer, String> {
    let parsed = crate::argv::parse_titled(args, &OPTS, &["ref"])?;
    let text = |k: &str| parsed.opts.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let stated = match parsed.opts.get("intent").and_then(Value::as_str).map(str::trim) {
        Some("") => None,
        Some(word) => {
            let w = crate::text::collapse(word).to_lowercase();
            match fleetd_infra::intent::refused_choice(&w) {
                None => Some(w),
                Some(why) => return Err(why),
            }
        }
        None => None,
    };
    let mut got = Map::new();
    for dest in OPTS.iter().map(|o| o.1) {
        let value = match dest {
            "producer" => Value::Bool(true),
            "ref" => parsed.opts.get("ref").cloned().unwrap_or(json!([])),
            "note" | "kind" | "owner" => Value::from(text(dest)),
            // The stated stage, not the raw flag: a reported row holds `probe`/`scale` exactly as `add --intent`
            // does, so every surface reads it the same way.
            "intent" => stated.clone().map_or(Value::Null, Value::from),
            _ => parsed.opts.get(dest).cloned().unwrap_or(Value::Null),
        };
        got.insert(dest.into(), value);
    }
    got.insert("title".into(), Value::from(parsed.text.join(" ")));
    got.insert("verb".into(), Value::from("report"));
    let ranks = fleetd_infra::intent::PRIORITIES;
    let priority = text("priority");
    if !ranks.contains(&priority.as_str()) {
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
    let stated_intent = got.get("intent").cloned().unwrap_or(Value::Null);
    let digest = fleetd_infra::crypto::sha256_hex(compact(&Value::Object(got)).as_bytes());
    let now = crate::clock::now();
    record.locked(|r| {
        if let Some((id, request)) = r.report(&key) {
            if request != digest {
                return Err("event id already names a different report request".into());
            }
            return Ok((format!("replayed {id}"), false, None));
        }
        let existing = r.records().find(|row| s(row, "kind") == "task" && !closed(row) && s(row, "cause") == cause
            && s(row, "project") == project && row.get("scope").unwrap_or(&Value::Null) == &scope).cloned();
        let (mut row, outcome, event) = match &existing {
            Some(open) => {
                let mut row = open.clone();
                if stated.is_some() {
                    row.insert("intent".into(), stated_intent.clone());
                }
                let held = ranks.iter().position(|p| *p == s(&row, "priority"));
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
                if stated.is_some() {
                    row.insert("intent".into(), stated_intent.clone());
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
        let rev = row.get("rev").and_then(Value::as_i64).unwrap_or(0) + i64::from(event != "report-add");
        stamp(&mut row, event, by, if note.is_empty() { Value::Null } else { Value::from(note.as_str()) }, now);
        row.insert("rev".into(), Value::from(rev));
        if event == "report-add" {
            row.insert("touched".into(), Value::from(now));
        }
        let id = s(&row, "id").to_owned();
        let tell = if event == "report-add" { filed_tell(by, &row, &cause) } else { None };
        r.publish(row, existing.as_ref().map_or(Expect::Absent, Expect::Row))?;
        Ok((format!("{outcome}{id}"), true, tell))
    })
}

/// The DM a report's new owner reads and the name it goes to, when the filing named a seat other than the filer:
/// the filer itself and `unowned` tell nobody (a handoff's own rule, handoff::tell_new_owner).
fn filed_tell(by: &str, row: &Row, cause: &str) -> Option<(String, String)> {
    let owner = s(row, "owner");
    if owner.eq_ignore_ascii_case(by) || owner.eq_ignore_ascii_case("unowned") {
        return None;
    }
    let id = s(row, "id");
    Some((
        owner.to_owned(),
        format!(
            "[ACT] {id} is yours now: {by} reported it to you ({cause}). {id} ({})",
            crate::handoff::sentence(row)
        ),
    ))
}

/// A field `admit` reads, from what the report parsed.
fn parsed_field(opts: &Map<String, Value>, dest: &str, title: &[String]) -> Option<Value> {
    if dest == "title" {
        return Some(Value::from(title.join(" ")));
    }
    opts.get(dest).filter(|v| !v.is_null()).cloned()
}
