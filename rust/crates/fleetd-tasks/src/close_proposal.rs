//! COMPOSED, NOT BUILT: the proposal is already on the row (`verbs/close.rs` `decide`, recorded by `verbs.rs` `amend`),
//! the lead's name and the command that ends it are already printed (`close::way_out`), and the machine DM that reaches a
//! seat's inbox is already composed (`handoff::post_with`). This is the wake beside them: one DM to the project's lead,
//! on a row carrying the owner-ask label, the same minute the proposal lands. Every other row already has the lead's
//! digest as its way in (`stale::proposals`), so it is woken for this label alone.
//!
//! ONE PER ROW PER PROPOSAL: the text carries the proposal's own stamp (`at`), so a repeat of the same proposal is the
//! same words and a new proposal after a correction is new words; the seat reading the DM sees what it is, once.

use crate::handoff;
use crate::verbs::tagged_project;
use crate::ledger::Row;
use serde_json::Value;

/// Whether `row` carries the owner-ask label the console's On You page and the owner-wait resident both read
/// (`console.owner_ask_label`, default `owner-ask`): the rows this wake is for, and no others.
fn is_owner_ask(row: &Row, label: &str) -> bool {
    !label.is_empty()
        && row.get("labels")
            .and_then(Value::as_array)
            .is_some_and(|ls| ls.iter().filter_map(Value::as_str).any(|l| l == label))
}

/// The label the owner-ask pages read, from this root's settings — the same read `resident::ownerwait::Knobs::of` makes
/// (`resident::values_arc` over `<root>/settings.json`), so the page and this wake never disagree on what an ask is.
fn owner_ask_label(root: &std::path::Path) -> String {
    crate::resident::values_arc(root)
        .get("console.owner_ask_label")
        .and_then(Value::as_str)
        .unwrap_or("owner-ask")
        .trim()
        .to_owned()
}

/// Tell the project's lead, once, that `id` carries a close proposal an owner-ask row cannot wait on. Returns the line
/// the caller prints about it, or None when the row carries no owner-ask label (every other row's way in is the lead's
/// digest, `stale::proposals`).
///
/// The lead is the project's authored lead (`Tasks::project_lead`, the read `resident::ownerwait` composes with); the
/// text is the caller's own answer line, so what the seat read and what the lead is told are the same words.
pub(crate) fn wake_lead(t: &crate::Tasks, row: &Row, project: Option<&str>, id: &str, said: &str) -> Option<String> {
    let label = owner_ask_label(t.root());
    if !is_owner_ask(row, &label) {
        return None;
    }
    // The project `close::decide` resolved, else the row's own label; both read through the row's own fields.
    let project = project
        .map(str::to_owned)
        .or_else(|| tagged_project(row).map(str::to_owned))
        .filter(|p| !p.trim().is_empty());
    let Some(project) = project else {
        return Some(format!("  {id} carries the {label} label and names no project, so it names no lead: name one with fab task update {id} --project NAME --because TEXT"));
    };
    let Ok(lead) = t.project_lead(&project) else {
        return Some(format!("  {project}'s lead did not read, so {id} is NOT told; tell it yourself"));
    };
    let lead = lead.trim().to_owned();
    if lead.is_empty() {
        return Some(format!("  {project} has no registered lead, so {id} is NOT told; name one: fleet team set {project} --add SEAT:lead:FAMILY --reason TEXT --apply"));
    }
    let owner = row.get("owner").and_then(Value::as_str).unwrap_or("");
    if lead.eq_ignore_ascii_case(owner) {
        return Some(format!("  you are {project}'s lead and hold {id}, so nobody else is told: repeat the close yourself"));
    }
    let at = row.get("close_proposal").and_then(|p| p.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
    Some(handoff::post_with(
        t,
        &lead,
        &format!("{said} (proposal filed {at} by {}, for {project})", row.get("by").and_then(Value::as_str).unwrap_or("an unnamed seat")),
    ))
}