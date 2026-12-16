//! `fab task update` (gen3 fleetd/taskverbs.py: `parsed`'s update leg, `_mutate`'s, `_clock_fields`, `_moved_project` and
//! `_move_fields`): one row's priority, its project, or its clock, as one witnessed whole row published under the
//! record's lock with event `update`, which leaves `touched` as the clock leg set it.
//!
//! Not bound here: the authored project lead (gen3 seats.ops.project_lead over projectstate.lead_of, and the late rung's
//! lead_for_row with owner_cannot_act) is duty 3's registry read, which gen5 has not built; an unread lead confers no
//! authority, so a clock move by a seat that is neither the row's owner nor `seats.integrator_seat` is refused, as gen3
//! refuses it when the authored team does not read. The auto-meld notice gen3 sends after a P0/P1 move is not sent here
//! (no task verb in gen5 sends it yet).

use crate::argv::{Opt, Parsed};
use crate::goals::{self, Stop};
use crate::record::{closed, s, Expect, Record, Row};
use crate::settings::Settings;
use crate::text::{collapse, repr};
use crate::verbs::{flag, obj, said, stamp, Done};
use fleetd_infra::duty::Roster;
use serde_json::{json, Map, Value};
use std::path::Path;

/// gen3 `parsed`'s update options plus repeatable label edits (`--add-label` / `--remove-label`).
pub(crate) const OPTS: [Opt; 7] = [
    Opt("--priority", "priority", true, false),
    Opt("--project", "project", true, false),
    Opt("--due", "due", true, false),
    Opt("--recheck", "recheck", true, false),
    Opt("--add-label", "add_label", true, false),
    Opt("--remove-label", "remove_label", true, false),
    Opt("--because", "because", true, false),
];

/// Repeatable option dests parsed by `fab task update`.
pub(crate) const LABEL_APPENDS: [&str; 2] = ["add_label", "remove_label"];

/// Maximum length of a user task/goal label.
const LABEL_MAX: usize = 64;

/// The fleet's own project tag, which needs no registry (gen3 taskrows.OWN_PROJECT).
pub(crate) const OWN_PROJECT: &str = "fleet";

/// argparse's `choices=` for --priority: the ranks `tasks.priorities` names.
pub(crate) fn refused_choice(settings: &Settings, dest: &str, value: &str) -> Option<String> {
    if dest != "priority" || settings.priorities.iter().any(|p| p == value) {
        return None;
    }
    let ranks: Vec<String> = settings.priorities.iter().map(|p| repr(p)).collect();
    Some(format!("invalid choice: {} (choose from {})", repr(value), ranks.join(", ")))
}

/// The reason, as every leg of gen3's update reads it (taskverbs.py `_mutate`, `_move_fields`, `_clock_fields`): its
/// whitespace collapsed and its length whole, so a correction past a field's length is still a correction.
pub(crate) fn because(got: &Parsed) -> String {
    collapse(flag(&got.opts, "because").unwrap_or(""))
}

pub(crate) fn clock_asked(got: &Parsed) -> bool {
    got.opts.contains_key("due") || got.opts.contains_key("recheck")
}

pub(crate) fn labels_asked(got: &Parsed) -> bool {
    got.opts.contains_key("add_label") || got.opts.contains_key("remove_label")
}

fn clean_label(raw: &str, qa_label: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("invalid label {}: control characters are not allowed", repr(raw)));
    }
    let t = raw.trim();
    if t.is_empty() {
        return Err("label must be non-empty".into());
    }
    if t.len() > LABEL_MAX {
        return Err(format!("label {} exceeds {LABEL_MAX} characters", repr(t)));
    }
    if !t.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)) {
        return Err(format!(
            "invalid label {}: use only letters, digits, '.', '_', ':', '-'",
            repr(t)
        ));
    }
    if !qa_label.is_empty() && t == qa_label {
        return Err(format!(
            "label {} is managed by the QA hold (tasks.qa_label); use `fab task observed` to clear it",
            repr(t)
        ));
    }
    Ok(t.to_owned())
}

/// Validate, trim, deduplicate, and check add/remove label conflicts in-place on `fields`.
pub(crate) fn validate_labels(fields: &mut Map<String, Value>, settings: &Settings) -> Result<(), String> {
    let qa = settings.qa_label.trim();
    let collect = |key: &str| -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for item in fields.get(key).and_then(Value::as_array).into_iter().flatten() {
            let label = clean_label(item.as_str().unwrap_or(""), qa)?;
            if !out.contains(&label) {
                out.push(label);
            }
        }
        Ok(out)
    };
    let add = collect("add_label")?;
    let remove = collect("remove_label")?;
    if let Some(both) = add.iter().find(|l| remove.contains(l)) {
        return Err(format!("label {} cannot be both added and removed in one update", repr(both)));
    }
    if fields.contains_key("add_label") {
        fields.insert("add_label".into(), Value::Array(add.into_iter().map(Value::from).collect()));
    }
    if fields.contains_key("remove_label") {
        fields.insert("remove_label".into(), Value::Array(remove.into_iter().map(Value::from).collect()));
    }
    Ok(())
}

pub(crate) fn label_lists(fields: &Map<String, Value>) -> (Vec<String>, Vec<String>) {
    let read = |key: &str| -> Vec<String> {
        fields
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    (read("add_label"), read("remove_label"))
}

pub(crate) fn label_args(got: &Parsed) -> (Vec<String>, Vec<String>) {
    label_lists(&got.opts)
}

/// gen3 `parsed`'s update checks, read after its argparse and before the id is.
pub(crate) fn checked(got: &mut Parsed, settings: &Settings) -> Result<(), String> {
    let labels = labels_asked(got);
    let asked = ["priority", "project", "due", "recheck"]
        .iter()
        .filter(|k| got.opts.contains_key(**k))
        .count()
        + usize::from(labels);
    if asked != 1 {
        if labels {
            return Err("update takes exactly one of --priority, --project, --due, --recheck, or label edits (--add-label/--remove-label)".into());
        }
        return Err("update takes exactly one of --priority, --project, --due or --recheck".into());
    }
    if labels {
        validate_labels(&mut got.opts, settings)?;
    }
    let why = because(got);
    if clock_asked(got) && why.is_empty() {
        return Err("--due or --recheck needs --because TEXT naming why the clock moves".into());
    }
    if let Some(rank) = flag(&got.opts, "priority") {
        if settings.exception_priorities.iter().any(|p| p == rank) && why.is_empty() {
            return Err(format!("--priority {rank} leaves the ledger gate's count (bones.goal.ledger_exception_priorities), so it needs --because TEXT naming who set it, why, and when to look again"));
        }
    }
    if let Some(project) = flag(&got.opts, "project").map(|p| p.trim().to_owned()) {
        if project.is_empty() {
            return Err("--project names the project the row moves to".into());
        }
        if why.is_empty() {
            return Err("--project needs --because TEXT naming why the row moves".into());
        }
        got.opts.insert("project".into(), Value::from(project));
    }
    Ok(())
}

/// gen3 `_moved_project`: the project a move or an add may name: `fleet`, or a name `<state root>/registry.json`
/// publishes (a key of its `projects`, or a project's `name`). An absent registry publishes none; one that does not
/// read is UNREAD, and the name is refused rather than guessed.
pub(crate) fn moved_project(root: &Path, name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("--project names the project the row moves to".into());
    }
    if name == OWN_PROJECT {
        return Ok(name.into());
    }
    // Through the front's file link when the root is a front's (fleetd_infra::fs::shared_target).
    let projects = match fleetd_infra::fs::shared_target(&root.join("registry.json")).and_then(|p| crate::custody::read_no_follow(&p)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(e) => return Err(unread(&crate::text::strerror(&e), name)),
        Ok(bytes) => match fleetd_infra::json::decode::<Value>(&bytes) {
            Ok(Value::Object(doc)) => doc.get("projects").cloned().unwrap_or(Value::Null),
            Ok(_) => return Err(unread("the registry document is not an object", name)),
            Err(e) => return Err(unread(&e.to_string(), name)),
        },
    };
    let mut names: Vec<String> = Vec::new();
    for (key, rec) in projects.as_object().into_iter().flatten() {
        names.push(key.clone());
        if let Some(n) = rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
            names.push(n.into());
        }
    }
    names.sort();
    names.dedup();
    if names.iter().any(|n| n == name) {
        return Ok(name.into());
    }
    let shown: Vec<&str> = names.iter().take(10).map(String::as_str).collect();
    let more = if names.len() > 10 { ", ..." } else { "" };
    Err(format!("unknown project {} (the registry publishes: {}{more})", repr(name), shown.join(", ")))
}

fn unread(why: &str, name: &str) -> String {
    format!("the project registry is UNREAD (the reader FAILED, not a real hold): {why}; {} cannot be proven a project. Re-read with `fleet q projects` (or repair the registry file), or use the full id `task/N`, which always works.", repr(name))
}

/// Recheck the native task and its scope under the record lock, before editing it.
fn editable_row<'a>(r: &'a Record, id: &str, scope: Option<&str>) -> Result<&'a Row, String> {
    let current = r.get(id).ok_or_else(|| format!("no task {id} in the native record or the routed task union"))?;
    if s(current, "kind") != "task" {
        return Err(format!("{id} moved while it was read; run it again"));
    }
    if let Some(held) = current.get("scope").filter(|v| !v.is_null()) {
        if held.as_str() != scope {
            return Err("task belongs to a different native identity scope".into());
        }
    }
    Ok(current)
}

/// Write the bounded stand-down shape gen3's taskrows reader and Gen5's standdown_hold consume. This is not a
/// lifecycle or clock edit: it changes the hold and appends its witness without touching the row's other fields.
pub(crate) fn standdown(record: &mut Record, id: &str, by: &str, got: &Parsed, scope: Option<&str>) -> Result<Done, String> {
    let reason = collapse(&got.text.join(" "));
    if reason.is_empty() {
        return Err("standdown needs a non-empty reason".into());
    }
    // Gen3 standdown_contract caps the rendered payload at 4000 characters, excluding the numeric until.
    if reason.chars().count() + by.chars().count() + "reason".len() + "by".len() > 4000 {
        return Err("stand-down reason and author exceed the record's 4000-character bound".into());
    }
    record.locked(|r| {
        let current = editable_row(r, id, scope)?.clone();
        if !crate::handoff::may_move(r.root(), &r.settings, &current, by) {
            return Err("only the row owner, project lead or integrator may stand it down".into());
        }
        if closed(&current) {
            return Err(format!("{id} is {}; nothing to stand down", s(&current, "state")));
        }
        let now = crate::clock::now();
        let until = crate::clock::parse_when(flag(&got.opts, "until").unwrap_or_default(), now)
            .filter(|u| *u > now && !crate::clock::iso(*u).is_empty())
            .ok_or("--until must name a future UTC date, timestamp or duration (e.g. 4h)")?;
        let hold = json!({"reason": reason, "until": until, "by": by});
        if current.get("standdown") == Some(&hold) {
            return Ok(Done::Unchanged(said("fab task standdown", &format!("stood down {id}"))));
        }
        let mut row = current.clone();
        row.insert("standdown".into(), hold);
        let rev = current.get("rev").and_then(Value::as_u64).unwrap_or(0).checked_add(1)
            .ok_or("task revision cannot be advanced")?;
        row.insert("rev".into(), Value::from(rev));
        stamp(&mut row, "standdown", by, Value::from(reason), now);
        r.publish(row, Expect::Row(&current))?;
        Ok(Done::Wrote(format!("stood down {id} until {}", crate::clock::iso(until))))
    })
}

/// gen3 `_mutate`'s update leg, under the record's lock: the clock, the project, or the priority.
pub(crate) fn update(
    record: &mut Record,
    id: &str,
    by: &str,
    got: &Parsed,
    scope: Option<&str>,
    roster: &dyn Roster,
) -> Result<Done, String> {
    let why = because(got);
    record.locked(|r| {
        let current = editable_row(r, id, scope)?.clone();
        let now = crate::clock::now();
        let (mut row, note, message) = if clock_asked(got) {
            let row = match clock_fields(r, &current, got, by, &why, now, roster) {
                Ok(row) => row,
                Err(Stop::Same(line)) => return Ok(Done::Unchanged(line)),
                Err(Stop::No(why) | Stop::Held { why, .. }) => return Err(why),
            };
            (row, format!("clock move: {why}"), format!("updated {id}"))
        } else if let Some(target) = flag(&got.opts, "project") {
            let Some((row, old)) = move_fields(&current, target, by, now, &why) else {
                return Ok(Done::Unchanged(said("fab task update", &format!("unchanged {id}"))));
            };
            let note = format!("project {} -> {target}: {why}", old.as_deref().unwrap_or("unscoped"));
            (row, note, format!("moved {id} to project {target}"))
        } else if labels_asked(got) {
            let (add, remove) = label_args(got);
            let Some((row, note)) = label_fields(&current, &add, &remove, by, now, &why) else {
                return Ok(Done::Unchanged(said("fab task update", &format!("unchanged {id}"))));
            };
            (row, note, format!("updated {id}"))
        } else {
            let rank = flag(&got.opts, "priority").unwrap_or_default();
            let held = obj(&current, "priority_because").map(|h| s(h, "because")).unwrap_or("");
            if s(&current, "priority") == rank && (why.is_empty() || why == held) {
                return Ok(Done::Unchanged(said("fab task update", &format!("unchanged {id}"))));
            }
            let mut row = current.clone();
            row.insert("priority".into(), Value::from(rank));
            let note = if why.is_empty() {
                row.remove("priority_because");
                format!("priority {rank}")
            } else {
                row.insert("priority_because".into(), json!({"because": why, "by": by, "at": now}));
                format!("priority {rank}: {why}")
            };
            (row, note, format!("updated {id}"))
        };
        stamp(&mut row, "update", by, Value::from(note), now);
        row.insert("rev".into(), Value::from(current.get("rev").and_then(Value::as_u64).unwrap_or(0) + 1));
        r.publish(row, Expect::Row(&current))?;
        Ok(Done::Wrote(message))
    })
}

/// gen3 `_clock_fields`: a witnessed clock revision through Follow's own revise, each deadline moved at most
/// `task.due_move_max_h` past the one it replaces (an expired due is measured from now, and says so).
fn clock_fields(
    r: &Record,
    row: &Row,
    got: &Parsed,
    by: &str,
    why: &str,
    now: f64,
    roster: &dyn Roster,
) -> Result<Row, Stop> {
    if !crate::handoff::may_move(r.root(), &r.settings, row, by) {
        return Err(Stop::No("only the row owner, project lead or integrator may move its clock".into()));
    }
    if closed(row) {
        return Err(Stop::No(format!("{} is {}; its clock is stopped", s(row, "id"), s(row, "state"))));
    }
    let mut fields = Map::new();
    for k in ["due", "recheck"] {
        if let Some(v) = got.opts.get(k) {
            fields.insert(k.into(), v.clone());
        }
    }
    let mut new = goals::revised(r, row, &fields, by, roster, now, false, &mut Vec::new())?;
    new.insert("rev".into(), row.get("rev").cloned().unwrap_or(Value::Null));
    let pick = |rec: &Row| -> Map<String, Value> {
        ["due", "recheck_s", "touched"].iter().map(|k| ((*k).to_owned(), rec.get(*k).cloned().unwrap_or(Value::Null))).collect()
    };
    let (before, after) = (pick(row), pick(&new));
    let limit = r.settings.due_move_max_h * 3600.0;
    let mut rebased = false;
    for key in ["due", "recheck_s"] {
        let Some(mut new_at) = after[key].as_f64() else { continue };
        let mut old_at = before[key].as_f64();
        if key == "recheck_s" {
            old_at = old_at.map(|o| before["touched"].as_f64().unwrap_or(0.0) + o);
            new_at += after["touched"].as_f64().unwrap_or(0.0);
        }
        let base = match old_at {
            Some(old) if key == "due" && old < now => {
                rebased = true;
                now
            }
            Some(old) => old,
            None => now,
        };
        if new_at - base > limit {
            return Err(Stop::No(format!("clock move exceeds task.due_move_max_h ({} hours)", limit / 3600.0)));
        }
    }
    let mut moved = json!({"from": before, "to": after, "by": by, "at": now, "because": why});
    if rebased {
        moved["from_expired"] = Value::Bool(true);
    }
    new.insert("clock_move".into(), moved);
    Ok(new)
}

/// gen3 `_move_fields`: the row retagged to `target` with its witnessed project_move, and the tag it had; None when it
/// already carries it. A row's `about` wins over its `project` as its tag, so it moves too.
pub(crate) fn move_fields(row: &Row, target: &str, by: &str, now: f64, why: &str) -> Option<(Row, Option<String>)> {
    let tag = |k: &str| row.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    let old = tag("about").or_else(|| tag("project")).map(str::to_owned).or_else(|| {
        Some(s(row, "project").trim().to_owned()).filter(|p| !p.is_empty())
    });
    if old.as_deref() == Some(target) {
        return None;
    }
    let mut new = row.clone();
    new.insert("project".into(), Value::from(target));
    new.insert("project_move".into(), json!({"from": old, "to": target, "by": by, "at": now, "because": why}));
    if tag("about").is_some() {
        new.insert("about".into(), Value::from(target));
    }
    Some((new, old))
}

/// Apply validated `--add-label` / `--remove-label` mutations idempotently with a `label_update` witness and audit note.
/// Returns `None` when the row's labels already match the request (no-op).
pub(crate) fn label_fields(
    row: &Row,
    add: &[String],
    remove: &[String],
    by: &str,
    now: f64,
    why: &str,
) -> Option<(Row, String)> {
    let mut labels: Vec<Value> = row.get("labels").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut removed = Vec::new();
    for target in remove {
        let before = labels.len();
        labels.retain(|l| l.as_str() != Some(target.as_str()));
        if labels.len() != before {
            removed.push(target.clone());
        }
    }
    let mut added = Vec::new();
    for target in add {
        if !labels.iter().any(|l| l.as_str() == Some(target.as_str())) {
            labels.push(Value::from(target.as_str()));
            added.push(target.clone());
        }
    }
    if added.is_empty() && removed.is_empty() {
        return None;
    }
    let mut new = row.clone();
    new.insert("labels".into(), Value::Array(labels));
    let mut witness = json!({"added": added, "removed": removed, "by": by, "at": now});
    if !why.is_empty() {
        witness["because"] = Value::from(why);
    }
    new.insert("label_update".into(), witness);
    let summary: Vec<String> = added
        .iter()
        .map(|l| format!("+{l}"))
        .chain(removed.iter().map(|l| format!("-{l}")))
        .collect();
    let note = if why.is_empty() {
        format!("labels {}", summary.join(" "))
    } else {
        format!("labels {}: {why}", summary.join(" "))
    };
    Some((new, note))
}
