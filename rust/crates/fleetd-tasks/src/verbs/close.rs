//! Decide before taking either ledger's writer lock. A proposal is not an observation:
//! recording one must not clear a QA hold or grant credit for seeing a change work.
use super::{fold_verdict, full_task_id, s, tagged_project, Caller, Row, Settings, Tasks};
use crate::{commitproof, custodyserve, text};
use fleetd_chat::meld::block::shlex_quote;
use fleetd_seats::team::Team;
use serde_json::{json, Value};

pub(super) struct Decision<'a> {
    pub row: &'a Row,
    pub proposal: Option<Value>,
    /// Who can confirm `proposal` and the command that does it ([`way_out`]); empty when there is none.
    pub way_out: String,
    /// The lead closed first on a row that needs the lead's confirmation: who, and what the row lacked. The close writes it
    /// as `closed_on_lead_word`, so closes that no second seat read can be counted.
    pub lead_word: Option<Value>,
    pub zero_commit: bool,
}

impl Decision<'_> {
    pub fn check(&self, current: &Row, relinked: bool) -> Result<(), String> {
        // union::relinked resolves these two links in the read view, not in the locked ledger.
        // Neither is an input to close proof. Compare every other field, including the revision.
        let same = |(key, value): (&String, &Value)| {
            current.get(key).is_some_and(|v| v == value || (relinked && matches!(key.as_str(), "continues" | "order")))
        };
        if self.row.len() != current.len() || !self.row.iter().all(same) {
            return Err("task changed during close proof; read the current row and retry".into());
        }
        Ok(())
    }
}

/// A `measured` close's evidence: the row's work ran a measurement, never a trunk commit, so the fixed
/// reason `measured` cites what the measurement left — a POSTED chat row (the results post a room holds,
/// written `chat:ID` the way `fleet chat read` prints it) plus the job id or file it ran or wrote. The
/// chat id must resolve in the chat store; the job or file is the checkable pointer. Like every
/// zero-commit reason it still parks for the lead when the row lacks member/complete/scope.
fn measured(t: &Tasks, evidence: &str) -> Result<(), String> {
    let chat_dir = t.custody_domain().map(|d| d.chat_dir).unwrap_or_else(|| t.root().join("chat"));
    if crate::commitproof::chat_row_tokens(&chat_dir, &text::hex_ids(evidence)).is_empty() {
        return Err("a measured close cites a posted chat row id — the chat:ID `fleet chat read` prints — that a room holds; this note names none that does".into());
    }
    if !text::job_or_file(evidence) {
        return Err("a measured close also names the job id or file the measurement ran or wrote".into());
    }
    Ok(())
}

fn zero_commit(t: &Tasks, st: &Settings, row: &Row, reason: &str) -> Result<(), String> {
    if let Some(target) = reason.strip_prefix("duplicate-of ") {
        if full_task_id(target) && target != s(row, "id") && !target.starts_with("goal/") {
            return fold_verdict(t, st, target, Some(s(row, "id")));
        }
    }
    if let Some(quote) = reason.strip_prefix("owner-withdrawn \"").and_then(|q| q.strip_suffix('"')) {
        if !quote.trim().is_empty() && !quote.contains('"') {
            return Ok(());
        }
    }
    if reason == "measured" || reason.starts_with("measured ") {
        return measured(t, reason["measured".len()..].trim_start());
    }
    Err("a close needs a scoped trunk commit, duplicate-of <other task id>, owner-withdrawn \"<quote>\", or measured <chat row id> <job id or file>".into())
}

fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cites(note: &str, criterion: &str) -> bool {
    note.match_indices(criterion).any(|(at, _)| {
        let word = |c: char| c.is_alphanumeric() || c == '_';
        !note[..at].ends_with(word) && !note[at + criterion.len()..].starts_with(word)
    })
}

/// `note` without the row's own criteria, which a close must quote word for word: a hash inside a criterion ("red at <sha>, green at the tip") is the row's word, and read as the closer's citation it refused every close of that row.
pub(super) fn own_words(row: &Row, note: &str) -> String {
    let mut own = normalized(note);
    for criterion in row.get("criteria").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(normalized) {
        if !criterion.is_empty() && cites(&own, &criterion) {
            own = own.replace(&criterion, " ");
        }
    }
    if text::commit_cited(&own) { own } else { note.to_owned() }
}

/// What ends a pending proposal on `row`, for every answer that leaves one pending: the project's authored lead and the
/// close command with the whole pending reason, or why nobody can confirm it and the command that cures that.
fn way_out(row: &Row, project: Option<&str>, team: &Result<Option<Team>, String>, reason: &str) -> String {
    let id = s(row, "id");
    let Some(project) = project else {
        return format!("this row names no registered project, so it has no lead to confirm it; name one: fab task update {id} --project NAME --because TEXT");
    };
    let team = match team {
        Ok(team) => team.as_ref(),
        Err(why) => return format!("who leads {project} is UNKNOWN: {why}"),
    };
    match team.and_then(Team::lead) {
        Some(lead) => format!("{project}'s lead is {lead}, who closes it with this command:\nfab task close {id} {}", shlex_quote(reason)),
        None => format!(
            "{project} has no registered lead, so nobody can confirm it; the owner's Projects page or a seat holding {} names one: \
             fleet team set {project} --expect {} --add SEAT:lead:FAMILY --reason TEXT --apply",
            fleetd_seats::team::TEAM_GRANT, team.map_or(0, |t| t.v)
        ),
    }
}

/// What a close that is written does to the row's proposal fields, in both ledgers: the pending proposal ends, and the word
/// of a lead who closed alone is kept (an earlier close's word, on a row reopened since, is not).
pub(super) fn settle(row: &mut Row, decision: Option<&Decision<'_>>) {
    row.remove("close_proposal");
    row.remove("closed_on_lead_word");
    if let Some(word) = decision.and_then(|d| d.lead_word.clone()) {
        row.insert("closed_on_lead_word".into(), word);
    }
}

/// The rank the CLI close door mints for `by` on `row` (the sig-v2 epistemic-rank port): `"ruled"` when the
/// closer is the fleet owner (`chat.owner_names`) or the row's project lead AND not the row's own owner —
/// authority ruling over somebody else's row — else `"told"`. The lead is read exactly as `decide` reads it:
/// the authored team of the row's project. An unread team or registry names no lead, as it does for `decide`.
pub(super) fn close_rank(root: &std::path::Path, st: &Settings, row: &Row, by: &str) -> &'static str {
    if crate::record::owner_of(row).eq_ignore_ascii_case(by) {
        return "told";
    }
    let me = by.to_lowercase();
    if crate::owner::owner_names(st).contains(&me) {
        return "ruled";
    }
    let project = custodyserve::project_key(root, tagged_project(row));
    let lead = project.as_deref().and_then(|key| {
        let policy = fleetd_seats::team::home_policy(root).ok()?;
        fleetd_seats::team::team_of(root, key, &policy).ok().flatten()
    }).and_then(|team| team.lead());
    match lead {
        Some(lead) if lead.eq_ignore_ascii_case(by) => "ruled",
        _ => "told",
    }
}

pub(super) fn decide<'a>(
    t: &Tasks, st: &Settings, row: &'a Row, caller: &Caller, by: &str, note: &str,
    verdict: Option<&(String, String)>,
) -> Result<Decision<'a>, String> {
    let reason = normalized(note);
    if row.get("intent").and_then(Value::as_str) == Some("work") && verdict.is_none() {
        return Err(
            "a work row closes on its verdict: cite what it learned (--learned) and the end date it \
             promised (--ended), never product credit"
                .into(),
        );
    }
    let criteria = row.get("criteria").and_then(Value::as_array);
    let complete = criteria.is_some_and(|items| !items.is_empty() && items.iter().all(|item| {
        item.as_str().is_some_and(|s| !s.trim().is_empty())
    }));
    // `measured` declares the close has no trunk commit, so its note is read by the zero-commit door even
    // when it carries a commit-shaped token: the typed chat receipt is filtered there, and a bare hex that
    // is not a posted chat row is refused by the evidence check, never mistaken for a commit claim.
    let measured_close = reason == "measured" || reason.starts_with("measured ");
    let zero = measured_close || !text::commit_cited(note);
    if zero {
        zero_commit(t, st, row, &reason)?;
    } else {
        for criterion in criteria.into_iter().flatten().filter_map(Value::as_str).map(normalized) {
            if !criterion.is_empty() && !cites(&reason, &criterion) {
                return Err("cite each done criterion from this task verbatim alongside the commit".into());
            }
        }
    }
    let project = custodyserve::project_key(t.root(), tagged_project(row));
    let team = project.as_deref().map_or(Ok(None), |key| {
        fleetd_seats::team::team_of(t.root(), key, &fleetd_seats::team::home_policy(t.root())?)
    });
    // The hub enrolls every seat under one estate id that no registry key resolves, so the caller's enrolled project alone
    // made every live seat, each lead included, a stranger to its own project. The authored team names its seats.
    let seated = team.as_ref().ok().and_then(Option::as_ref).is_some_and(|team| {
        team.members.iter().any(|m| m["seat"].as_str().is_some_and(|seat| seat.eq_ignore_ascii_case(by)))
    });
    let member = seated || (project.is_some() && project == custodyserve::project_key(t.root(), caller.project_id));
    let prior = row.get("close_proposal");
    let needs_lead = !member || !complete || !commitproof::has_close_scope(row) || prior.is_some();
    let settled = |lead_word| Decision { row, proposal: None, way_out: String::new(), lead_word, zero_commit: zero };
    if !needs_lead {
        return Ok(settled(None));
    }
    let lead = team.as_ref().ok().and_then(Option::as_ref).and_then(Team::lead);
    let is_lead = lead.is_some_and(|lead| lead.eq_ignore_ascii_case(by));
    // A project move cannot transfer a proposal or leave the new lead unable to receive one.
    let mut prior = prior.filter(|pending| pending.get("project") == Some(&json!(project)));
    if let Some(pending) = prior {
        let held = pending.get("reason").and_then(Value::as_str).unwrap_or_default();
        let proposer = pending.get("by").and_then(Value::as_str);
        if held == reason {
            if is_lead { return Ok(settled(None)); }
            // Reuse the original timestamp so both ledgers recognize a retry as unchanged.
        } else if !is_lead && project.is_some() && proposer == Some(by) {
            // Correct, never confirm. Both writers append the proved replacement after checking the
            // original row under lock, preserving the earlier proposal in the same ledger's history.
            prior = None;
        } else {
            return Err(format!(
                "a different close proposal is pending from {}, and only the project lead's close with that proposal's exact reason ends it; {}",
                proposer.unwrap_or("an unnamed seat"), way_out(row, project.as_deref(), &team, held)
            ));
        }
    } else if is_lead {
        // A proposal would only ask this same seat for this same call again: nobody else reads it in between.
        let lacked: Vec<&str> = [(!commitproof::has_close_scope(row), "scope"), (!complete, "criterion")]
            .into_iter().filter_map(|(lacks, what)| lacks.then_some(what)).collect();
        return Ok(settled((!lacked.is_empty()).then(|| json!({"by": by, "lacked": lacked, "at": super::now()}))));
    }
    let way_out = way_out(row, project.as_deref(), &team, &reason);
    let proposal = prior.cloned().unwrap_or_else(|| json!({"reason": reason, "by": by, "project": project, "at": super::now()}));
    Ok(Decision { row, proposal: Some(proposal), way_out, lead_word: None, zero_commit: zero })
}
