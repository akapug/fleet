//! Refuses a build brief for a plan part whose accepted cases file still has unplaced insights or guard lines missing
//! their three required answers (`happened`, `cost`, `without`) or asking for a guard on a `"never seen"` + `undoable`
//! problem (which must be a note / refused, never a guard), or when the bound `plan_rev` / epoch is stale, the target
//! part is unknown in the cases file, or the dispatch ledger / cases file cannot be read.
//!
//! Uses `fleetd_chat::meld::cases` directly as the single canonical JSONL schema, `O_NOFOLLOW` fail-closed reader,
//! revision/epoch checker, part validator, and 3-question + `"never seen"`/`undoable` guard validator shared with meld
//! close and `fleet chat meld cases`.
//!
//! Joined through the work assignment (`fab dispatch send --plan-cases PATH --part PART [--plan-rev REV]`) of the seat the
//! call is judged by (`ProductionRuleHost::judged_seat`: a Claude seat's hook is unsigned), never a path the brief can omit; runs as a
//! native `PreToolUse` refusal in `chains.rs`, so live `classbrief.mode=fields` never downgrades it to a note.

use std::collections::BTreeMap;
use std::path::Path;

use fleetd_chat::meld::cases::{check_not_superseded, owner_list, OpenCaseEntry};
use fleetd_tasks::PlanAssignment;
use serde_json::Value;

use crate::Object;

/// The spawn tools covered by the plan-cases build gate (every CLI adapter normalizes its spawn tool onto these).
pub(crate) const SPAWN_TOOLS: [&str; 3] = ["Agent", "Task", "Workflow"];

/// Read-only helper kinds that are not build briefs and are never held by this gate.
const READ_ONLY_KINDS: [&str; 5] = ["explore", "explorer", "research", "reviewer", "plan"];

/// True when `tool` is a canonical spawn tool (`Agent`, `Task`, `Workflow`).
pub(crate) fn is_spawn_tool(tool: &str) -> bool {
    SPAWN_TOOLS.contains(&tool)
}

/// Extract an explicit `PART: <name>` header line from a brief (only structured line-start `PART:` headers,
/// never prose like "part of the parser").
fn explicit_part_header(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim_start_matches([' ', '\t', '-', '*', '`']);
        if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("part:") {
            let val = trimmed[5..].trim().trim_matches(['`', '"', '\'']);
            let tok = val.split_whitespace().next().unwrap_or("").trim_end_matches([',', ';', '.']);
            if !tok.is_empty() && !tok.starts_with('<') {
                return Some(tok.to_owned());
            }
        }
    }
    None
}

fn brief_text(payload: &Object) -> String {
    let Some(ti) = payload.get("tool_input").and_then(Value::as_object) else {
        return String::new();
    };
    let desc = ti.get("description").and_then(Value::as_str).unwrap_or("");
    let prompt = ti.get("prompt").and_then(Value::as_str).unwrap_or("");
    format!("{desc}\n{prompt}")
}

fn is_build_brief(payload: &Object, settings: &BTreeMap<String, Value>) -> bool {
    let kind = payload
        .get("tool_input")
        .and_then(Value::as_object)
        .and_then(|ti| ti.get("subagent_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if kind.is_empty() {
        return true;
    }
    let configured_build = settings
        .get("classbrief.agent_types")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().filter_map(Value::as_str).any(|k| k.eq_ignore_ascii_case(kind)));
    if configured_build {
        return true;
    }
    !READ_ONLY_KINDS.iter().any(|ro| ro.eq_ignore_ascii_case(kind))
}

fn select_assignments<'a>(bindings: &'a [PlanAssignment], brief: &str) -> Vec<&'a PlanAssignment> {
    if bindings.len() <= 1 {
        return bindings.iter().collect();
    }
    if let Some(header_part) = explicit_part_header(brief) {
        let matched: Vec<&PlanAssignment> = bindings
            .iter()
            .filter(|b| b.plan_part.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(&header_part)))
            .collect();
        if !matched.is_empty() {
            return matched;
        }
    }
    let matched_id_or_lane: Vec<&PlanAssignment> = bindings
        .iter()
        .filter(|b| {
            let short_id = &b.dispatch_id[..b.dispatch_id.len().min(8)];
            (!short_id.is_empty() && brief.contains(short_id))
                || b.task.as_deref().is_some_and(|t| !t.is_empty() && brief.contains(t))
                || (!b.lane.is_empty() && brief.contains(&b.lane))
        })
        .collect();
    if !matched_id_or_lane.is_empty() {
        return matched_id_or_lane;
    }
    // Fail closed when multiple active build assignments exist and the brief omits which one it builds.
    bindings.iter().collect()
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(12)]
}

fn unblock_hint(room: Option<&str>, cases_path: &str) -> String {
    match room.map(str::trim).filter(|r| !r.is_empty()) {
        Some(room) => format!(
            "Unblock: `fleet chat meld cases {room} --place <id> --at <file:line|test|board>` or `fleet chat meld cases {room} --refuse <id> --why <reason>`"
        ),
        None => format!(
            "Unblock: `fleet chat meld cases --file {cases_path} --place <id> --at <file:line|test|board>` or `fleet chat meld cases --file {cases_path} --refuse <id> --why <reason>`"
        ),
    }
}

/// Evaluate the plan-cases spawn check for a `PreToolUse` spawn call against the seat's work-assignment bindings.
/// Returns `Some(refusal_reason)` when the dispatch ledger / assignment failed to load, when any bound plan part has
/// blocking cases (unplaced, incomplete guard, or `"never seen"` + `undoable` guard), when the bound `plan_rev` or
/// epoch is stale, when the target part does not exist in the cases file, or when the cases file is unreadable /
/// symlinked / malformed.
pub(crate) fn refusal(
    payload: &Object,
    bindings: &Result<Vec<PlanAssignment>, String>,
    settings: &BTreeMap<String, Value>,
) -> Option<String> {
    let tool = payload.get("tool_name").and_then(Value::as_str)?;
    if !is_spawn_tool(tool) || !is_build_brief(payload, settings) {
        return None;
    }
    let bindings = match bindings {
        Ok(list) if list.is_empty() => return None,
        Ok(list) => list.as_slice(),
        Err(why) => {
            return Some(format!(
                "[fleet plan-cases] REFUSED before send: could not read active build work assignments: {why}\n\
                 Way on: repair or restore the dispatch ledger (`dispatches.jsonl`) and any malformed build dispatch row so plan-cases bindings can be verified before starting build work."
            ));
        }
    };
    let brief = brief_text(payload);
    let header_part = explicit_part_header(&brief);
    let selected = select_assignments(bindings, &brief);

    let mut sections = Vec::new();
    for assignment in selected {
        let part_owned = assignment.plan_part.clone().or_else(|| header_part.clone());
        let part_label = part_owned.as_deref().unwrap_or("<all parts>");
        let rev_label = assignment
            .plan_rev
            .as_deref()
            .map(|r| format!(", rev {r}"))
            .unwrap_or_default();
        let path = Path::new(&assignment.plan_cases);
        let summary = match owner_list(path) {
            Ok(s) => s,
            Err(why) => {
                sections.push(format!(
                    "plan part `{part_label}` (dispatch {}{rev_label}, cases `{}`): {why}",
                    short_id(&assignment.dispatch_id),
                    assignment.plan_cases,
                ));
                continue;
            }
        };
        if let Err(why) = check_not_superseded(path, &summary) {
            sections.push(format!(
                "plan part `{part_label}` (dispatch {}{rev_label}, cases `{}`): {why}",
                short_id(&assignment.dispatch_id),
                assignment.plan_cases,
            ));
            continue;
        }
        if let Some(expected_rev) = assignment.plan_rev.as_deref() {
            if let Err(why) = summary.check_revision(expected_rev) {
                sections.push(format!(
                    "plan part `{part_label}` (dispatch {}{rev_label}, cases `{}`): {why}",
                    short_id(&assignment.dispatch_id),
                    assignment.plan_cases,
                ));
                continue;
            }
        }
        let open_entries: Vec<&OpenCaseEntry> = match part_owned.as_deref() {
            Some(part) => match summary.open_for_part(part) {
                Ok(entries) => entries,
                Err(why) => {
                    sections.push(format!(
                        "plan part `{part_label}` (dispatch {}{rev_label}, cases `{}`): {why}",
                        short_id(&assignment.dispatch_id),
                        assignment.plan_cases,
                    ));
                    continue;
                }
            },
            None => summary.open_cases.iter().collect(),
        };
        if !open_entries.is_empty() {
            let blocking: Vec<String> = open_entries
                .iter()
                .map(|case| {
                    let tag = if case.owner_point { " [owner-point]" } else { "" };
                    format!("- {}{tag}: \"{}\" — {}", case.id, case.insight, case.reasons.join("; "))
                })
                .collect();
            let hint = unblock_hint(summary.room.as_deref(), &assignment.plan_cases);
            sections.push(format!(
                "plan part `{part_label}` (dispatch {}{rev_label}, cases `{}`) has {} blocking case(s):\n{}\n{hint}",
                short_id(&assignment.dispatch_id),
                assignment.plan_cases,
                blocking.len(),
                blocking.join("\n"),
            ));
        }
    }

    if sections.is_empty() {
        return None;
    }
    Some(format!(
        "[fleet plan-cases] REFUSED before send: {}\n\
         Way on: run `fleet chat meld cases <room> --place <id> --at <file:line|test|board>` (sets `state=\"placed\"` with `placed_at`) \
         or `fleet chat meld cases <room> --refuse <id> --why <reason>` (sets `state=\"refused\"` with `refused_why`; pass `--file <path>` when no room is bound). \
         Every active guard case must answer `happened` (link/count or \"never seen\"), `cost` (what it costs honest work), \
         and `without` (what happens without it), and a \"never seen\" + undoable case must not request a guard (refuse it as a note instead).",
        sections.join("\n\n"),
    ))
}
