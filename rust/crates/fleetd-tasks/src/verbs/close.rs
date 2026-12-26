//! Decide before taking either ledger's writer lock. A proposal is not an observation:
//! recording one must not clear a QA hold or grant credit for seeing a change work.
use super::{fold_verdict, full_task_id, s, tagged_project, Caller, Row, Settings, Tasks};
use crate::{commitproof, custodyserve, text};
use fleetd_bones::seat_passes::lifecycle::same_seat;
use fleetd_chat::meld::block::shlex_quote;
use fleetd_seats::team::Team;
use serde_json::{json, Map, Value};

pub(super) struct Decision<'a> {
    pub row: &'a Row,
    pub proposal: Option<Value>,
    /// Who can confirm `proposal` and the command that does it ([`way_out`]); empty when there is none.
    pub way_out: String,
    /// The lead closed first on a row that needs the lead's confirmation: who, and what the row lacked. The close writes it
    /// as `closed_on_lead_word`, so closes that no second seat read can be counted.
    pub lead_word: Option<Value>,
    pub zero_commit: bool,
    /// The project's lead ended another call's pending proposal by its exact reason, its evidence read again here.
    pub confirms: bool,
    pub project: Option<String>,
    pub self_close: Option<Value>,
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
    let chat_dir = t.chat_dir();
    if crate::commitproof::chat_row_tokens(&chat_dir, &text::hex_ids(evidence)).is_empty() {
        return Err("a measured close cites a posted chat row id — the chat:ID `fleet chat read` prints — that a room holds; this note names none that does".into());
    }
    if !text::job_or_file(evidence) {
        return Err("a measured close also names the job id or file the measurement ran or wrote".into());
    }
    Ok(())
}

/// A `met-by` close's evidence: a criterion can be met in a room, with no commit and nothing measured, so the fixed reason
/// `met-by` cites the chat row that met it beside every criterion, word for word. The row must be posted, and later than the
/// task. The door cannot judge what the row says, so `decide` always asks the project's lead to confirm it.
fn met_by(t: &Tasks, row: &Row, evidence: &str) -> Result<(), String> {
    let (cited, quoted) = evidence.split_once(' ').unwrap_or((evidence, ""));
    let id = cited.strip_prefix("chat:").unwrap_or(cited);
    if !fleetd_chat::render::is_row_id(id) {
        return Err("a met-by close names a chat row id first: met-by chat:ROW, then each criterion".into());
    }
    let mut criteria = row.get("criteria").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).map(normalized).filter(|c| !c.is_empty()).peekable();
    if criteria.peek().is_none() || !criteria.all(|criterion| cites(quoted, &criterion)) {
        return Err("a met-by close quotes each done criterion of this task, word for word, after the chat row id; a task with no criterion has none to meet".into());
    }
    let (post, _) = crate::goalcriteria::locate_chat_row(t, id, "a met-by close")?;
    let posted = post.get("ts").and_then(Value::as_str).and_then(crate::clock::parse_stamp);
    let filed = row.get("created").and_then(|at| at.as_f64().or_else(|| crate::clock::parse_stamp(at.as_str()?)));
    match (posted, filed) {
        (Some(posted), Some(filed)) if posted >= filed => Ok(()),
        (Some(_), Some(_)) => Err(format!("chat row {id} is older than the task, so it did not meet it")),
        _ => Err(format!("whether chat row {id} is later than the task is UNKNOWN: one of them carries no time")),
    }
}

/// Whether `reason` is one of the fixed reasons whose note may hold a commit-shaped token that is evidence of its own kind
/// (a chat row id), never a commit claim.
fn cites_chat(reason: &str) -> bool {
    ["measured", "met-by"].iter().any(|word| reason.strip_prefix(word).is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')))
}

/// Whether `note` is a zero-commit reason, by its words alone: what an idempotent retry of a saved close asks.
pub(super) fn zero_reason(note: &str) -> bool {
    let reason = normalized(note);
    cites_chat(&reason) || reason.starts_with("duplicate-of ") || reason.starts_with("owner-withdrawn \"")
}

/// The ends of a row that no commit proves, said by each refusal that asks for one: a door that names one kind of proof only leaves dead rows open and gets a sha invented.
pub(super) fn other_ends(id: &str) -> String {
    format!(
        "A criterion met by a chat row, not a commit: fab task close {id} 'met-by chat:ROW <each criterion, word for word>', which the project's lead confirms. \
         No longer needed, so not done: the project's lead ends it with fleet step {id} --abandon 'WHY'"
    )
}

pub(super) fn record_refusal(root: &std::path::Path, st: &Settings, verb: &str, id: &str, by: &str, why: &str) {
    crate::places::log(
        &root.join(&st.task_refusal_ledger_file),
        &json!({"at": crate::clock::now(), "ok": false, "door": "task", "verb": verb, "row": id, "by": by, "why": why}),
    );
}

/// Parse an `owner-withdrawn` close note.
fn parse_owner_withdrawn(reason: &str) -> Option<Result<&str, (String, Option<String>)>> {
    if reason != "owner-withdrawn" && !reason.starts_with("owner-withdrawn ") {
        return None;
    }
    if let Some(quote) = reason.strip_prefix("owner-withdrawn \"").and_then(|q| q.strip_suffix('"')) {
        if !quote.trim().is_empty() && !quote.contains('"') {
            return Some(Ok(quote));
        }
    }
    if let Some(after_open) = reason.strip_prefix("owner-withdrawn \"") {
        if let Some((inner, rest)) = after_open.split_once('"') {
            let tail = rest.trim();
            if !inner.trim().is_empty() && !tail.is_empty() {
                return Some(Err((
                    format!("owner-withdrawn takes only the owner's quoted words with nothing after the closing quote (drop `{tail}`)"),
                    Some(format!("owner-withdrawn \"{inner}\"")),
                )));
            }
            if inner.trim().is_empty() {
                return Some(Err((
                    "owner-withdrawn needs the owner's words inside the quotes: owner-withdrawn \"<quote>\"".into(),
                    None,
                )));
            }
        }
    }
    Some(Err((
        "owner-withdrawn needs the owner's words in double quotes with no inner quotes and nothing after the closing quote: owner-withdrawn \"<quote>\"".into(),
        None,
    )))
}

/// Whether `note` is a valid `owner-withdrawn "<quote>"` close (used by `hold_why` so a withdrawn row never
/// parks as awaiting-qa).
pub(crate) fn is_owner_withdrawn(note: &str) -> bool {
    matches!(parse_owner_withdrawn(&normalized(note)), Some(Ok(_)))
}

pub(crate) fn ready_for_note(row: &Row, note: &str, sha: Option<&str>, tail: Option<&str>) -> String {
    let id = s(row, "id");
    let reason = normalized(note);
    if let Some(parsed) = parse_owner_withdrawn(&reason) {
        let form = match &parsed {
            Ok(_) => reason.as_str(),
            Err((_, Some(clean))) => clean.as_str(),
            Err((_, None)) => "owner-withdrawn \"<quote>\"",
        };
        let mut words = vec!["fab".into(), "task".into(), "close".into(), id.into(), shlex_quote(form)];
        if let Some(tail) = tail {
            words.push(tail.to_owned());
        }
        return format!("Ready: {}", words.join(" "));
    }
    if reason.starts_with("duplicate-of ") || cites_chat(&reason) {
        let mut words = vec!["fab".into(), "task".into(), "close".into(), id.into(), shlex_quote(&reason)];
        if let Some(tail) = tail {
            words.push(tail.to_owned());
        }
        return format!("Ready: {}", words.join(" "));
    }
    ready_command(row, sha, tail)
}

pub(crate) fn ready_command(row: &Row, sha: Option<&str>, tail: Option<&str>) -> String {
    let id = s(row, "id");
    let mut words: Vec<String> = vec!["fab".into(), "task".into(), "close".into(), id.into(),
        sha.unwrap_or("FULL-SHA").to_owned()];
    for criterion in row.get("criteria").and_then(Value::as_array).into_iter().flatten() {
        if let Some(text) = criterion.as_str().map(str::trim).filter(|t| !t.is_empty()) {
            // A criterion that itself carries a commit-shaped sha is the closer's evidence, not the row's done-word:
            // echoing it would put that sha in the refusal beside the one the door asked about (close_scoped_ref:827).
            if !text::commit_cited(text) {
                words.push(shlex_quote(text));
            }
        }
    }
    if let Some(tail) = tail {
        words.push(tail.to_owned());
    }
    format!("Ready: {}", words.join(" "))
}

fn zero_commit(t: &Tasks, st: &Settings, row: &Row, reason: &str) -> Result<(), String> {
    if let Some(target) = reason.strip_prefix("duplicate-of ") {
        if full_task_id(target) && target != s(row, "id") && !target.starts_with("goal/") {
            return fold_verdict(t, st, target, Some(s(row, "id")));
        }
    }
    if let Some(parsed) = parse_owner_withdrawn(reason) {
        return parsed.map(|_| ()).map_err(|(why, _)| why);
    }
    if reason == "measured" || reason.starts_with("measured ") {
        return measured(t, &own_words(row, &reason["measured".len()..]));
    }
    if let Some(evidence) = reason.strip_prefix("met-by").filter(|_| cites_chat(reason)) {
        return met_by(t, row, evidence.trim_start());
    }
    Err(format!("a close needs a scoped trunk commit, duplicate-of <other task id>, owner-withdrawn \"<quote>\", or measured <chat row id> <job id or file>. {}", other_ends(s(row, "id"))))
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
    let mut criteria: Vec<String> =
        row.get("criteria").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(normalized).collect();
    criteria.sort_by_key(|criterion| std::cmp::Reverse(criterion.len()));
    for criterion in criteria {
        if !criterion.is_empty() && cites(&own, &criterion) {
            own = own.replace(&criterion, " ");
        }
    }
    own
}

/// The flags a close was made with, as command words ("--cause", "land-line", ...). A proposal keeps them, because the lead's
/// close owes the same ones: a late row its cause, a work row its verdict, a commit held elsewhere its checkout.
fn flag_words(got: &Map<String, Value>) -> Vec<Value> {
    let mut words = Vec::new();
    for super::Opt(name, key, ..) in super::fenced_opts("close").0 {
        match got.get(*key) {
            Some(Value::Bool(true)) => words.push(json!(name)),
            Some(Value::String(value)) if !value.trim().is_empty() => words.extend([json!(name), json!(value)]),
            _ => {}
        }
    }
    words
}

/// What ends a pending proposal on `row`, for every answer that leaves one pending: the project's authored lead and the
/// close command with the proposal's flags and whole reason, or why nobody can confirm it and the command that cures that.
pub(crate) fn way_out(row: &Row, project: Option<&str>, team: &Result<Option<Team>, String>, proposal: &Value) -> String {
    let id = s(row, "id");
    let Some(project) = project else {
        return format!("this row names no registered project, so it has no lead to confirm it; name one: fab task update {id} --project NAME --because TEXT");
    };
    let team = match team {
        Ok(team) => team.as_ref(),
        Err(why) => return format!("who leads {project} is UNKNOWN: {why}"),
    };
    match team.and_then(Team::lead) {
        Some(lead) => {
            let flags: Vec<&str> = proposal["flags"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let owes = !flags.contains(&"--cause") && crate::duetruth::owes_cause(row, super::now());
            let cause = if owes { format!(", adding --cause and one of {} (it closes late)", crate::duetruth::CAUSES.join(", ")) } else { String::new() };
            let mut printed: Vec<&str> = Vec::with_capacity(flags.len());
            let mut skip_value = false;
            for flag in &flags {
                if skip_value { skip_value = false; continue; }
                if *flag == "--because" { skip_value = true; continue; }
                printed.push(flag);
            }
            let words: Vec<String> = printed.into_iter().chain(proposal["reason"].as_str()).map(shlex_quote).collect();
            format!("{project}'s lead is {lead}, who closes it with this command{cause}:\nfab task close {id} {}", words.join(" "))
        }
        None => format!(
            "{project} has no registered lead, so nobody can confirm it; the owner's Projects page or a seat holding {} names one: \
             fleet team set {project} --expect {} --add SEAT:lead:FAMILY --reason TEXT --apply",
            fleetd_seats::team::TEAM_GRANT, team.map_or(0, |t| t.v)
        ),
    }
}

/// How the land meter words a trunk commit that reverts work and names a row: the evidence line's middle, after the commit
/// and the branch it reached.
pub const REVERT_WORDS: &str = " as a revert and its message names ";

pub(crate) fn reverted(rank: &str, evidence: &str) -> bool {
    rank == "measured" && evidence.contains(REVERT_WORDS)
}

/// What a close that is written does to the row's proposal fields, in both ledgers: the pending proposal ends, and the word
/// of a lead who closed alone is kept (an earlier close's word, on a row reopened since, is not). A hold an earlier close
/// left (`qa_close` and the `qa` label) ends with it: a closed row owes no check.
pub(super) fn settle(row: &mut Row, decision: Option<&Decision<'_>>, qa: &str) {
    if row.remove("qa_close").is_some() {
        if let Some(labels) = row.get_mut("labels").and_then(Value::as_array_mut) {
            labels.retain(|label| label.as_str() != Some(qa.trim()));
        }
    }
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
    let seat_aliases = fleetd_seats::record::current_names(root);
    if same_seat(crate::record::owner_of(row), by, &seat_aliases) {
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
        Some(lead) if same_seat(&lead, by, &seat_aliases) => "ruled",
        _ => "told",
    }
}

pub(super) fn second_time_runs(t: &Tasks, row: &Row, note: &str) -> Result<bool, String> {
    let own = own_words(row, note);
    if !crate::secondtime::opened_here(row) || own.starts_with("duplicate-of ") || own.starts_with("owner-withdrawn ") {
        return Ok(false);
    }
    crate::secondtime::runs(t.root(), tagged_project(row), row, &own).map(|()| true)
}

pub(super) fn decide<'a>(
    t: &Tasks, st: &Settings, row: &'a Row, caller: &Caller, by: &str, note: &str,
    got: &Map<String, Value>,
) -> Result<Decision<'a>, String> {
    let reason = normalized(note);
    let flags = flag_words(got);
    if row.get("intent").and_then(Value::as_str).and_then(fleetd_infra::intent::read) == Some("probe") && super::verdict_of(got).is_none() {
        return Err(
            "a probe row closes on its verdict: cite what it learned (--learned) and the end date it \
             promised (--ended), never product credit"
                .into(),
        );
    }
    let runs = second_time_runs(t, row, note)?;
    let criteria = row.get("criteria").and_then(Value::as_array);
    let complete = criteria.is_some_and(|items| !items.is_empty() && items.iter().all(|item| {
        item.as_str().is_some_and(|s| !s.trim().is_empty())
    }));
    let project = custodyserve::project_key(t.root(), tagged_project(row));
    let seat_aliases = fleetd_seats::record::current_names(t.root());
    let team = project.as_deref().map_or(Ok(None), |key| {
        fleetd_seats::team::team_of(t.root(), key, &fleetd_seats::team::home_policy(t.root())?)
    });
    let lead = team.as_ref().ok().and_then(Option::as_ref).and_then(Team::lead);
    let is_lead = lead.as_ref().is_some_and(|lead| same_seat(lead, by, &seat_aliases));
    let own_seat = st.seat_closes_own && !is_lead && same_seat(crate::record::owner_of(row), by, &seat_aliases);
    let owner_ask = st.seat_closes_own && !is_lead && {
        let label = crate::resident::ownerwait::Knobs::of(&crate::resident::values(t.root())).label;
        crate::resident::ownerwait::is_owner_ask(row, &label)
    };
    let words = own_words(row, note);
    let other_proposal = row.get("close_proposal").is_some_and(|pending| {
        let same_proj = match (pending.get("project").and_then(Value::as_str), project.as_deref()) {
            (Some(held), Some(_)) => custodyserve::project_key(t.root(), Some(held)).as_ref() == project.as_ref(),
            _ => pending.get("project") == Some(&json!(project)),
        };
        let same_by = pending.get("by").and_then(Value::as_str).is_some_and(|who| same_seat(who, by, &seat_aliases));
        !(same_proj && same_by)
    });
    if own_seat && !owner_ask && !other_proposal && complete && !zero_reason(note) && commitproof::has_close_scope(row) {
        let judged = super::selfclose::judge(&super::selfclose::Call {
            root: t.root(),
            chat_dir: t.chat_dir(),
            row,
            git_timeout: st.git_timeout,
            cited: text::cited(&words),
            repo: super::flag(got, "repo"),
            cause: super::flag(got, "cause"),
            project: project.as_deref(),
            union_fab_home: &st.union_fab_home,
        });
        if let Some(judged) = judged {
            return Ok(Decision { row, proposal: None, way_out: String::new(), lead_word: None, zero_commit: false, confirms: false, project, self_close: Some(judged?) });
        }
    }
    // `measured` and `met-by` declare the close has no trunk commit, so their note is read by the zero-commit door even
    // when it carries a commit-shaped token: the typed chat receipt is filtered there, and a bare hex that
    // is not a posted chat row is refused by the evidence check, never mistaken for a commit claim.
    let zero = cites_chat(&reason) || !text::commit_cited(&own_words(row, note));
    let chat_met = zero && reason.starts_with("met-by ");
    if zero {
        if !runs { zero_commit(t, st, row, &reason)?; }
        if chat_met && own_seat && !owner_ask && !other_proposal && complete {
            let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
            if let Some((seen_by, seen_at)) = crate::resident::liveseen::owner_seen_since(row, by, closed_at, &seat_aliases) {
                let chat_id = reason
                    .strip_prefix("met-by")
                    .map(str::trim_start)
                    .and_then(|rest| rest.split_whitespace().next())
                    .map(|tok| tok.strip_prefix("chat:").unwrap_or(tok))
                    .unwrap_or("");
                return Ok(Decision {
                    row,
                    proposal: None,
                    way_out: String::new(),
                    lead_word: None,
                    zero_commit: true,
                    confirms: false,
                    project,
                    self_close: Some(json!({"met_by": chat_id, "seen_by": seen_by, "seen_at": seen_at})),
                });
            }
        }
    } else {
        for criterion in criteria.into_iter().flatten().filter_map(Value::as_str).map(normalized) {
            if !criterion.is_empty() && !cites(&reason, &criterion) {
                return Err(format!(
                    "cite each done criterion from this task verbatim alongside the commit. {}",
                    other_ends(s(row, "id"))
                ));
            }
        }
    }
    let seated = team.as_ref().ok().and_then(Option::as_ref).is_some_and(|team| {
        team.members.iter().any(|m| m["seat"].as_str().is_some_and(|seat| same_seat(seat, by, &seat_aliases)))
    });
    let member = seated || (project.is_some() && project == custodyserve::project_key(t.root(), caller.project_id));
    let prior = row.get("close_proposal");
    let needs_lead = !member || !complete || !commitproof::has_close_scope(row) || prior.is_some() || chat_met || owner_ask;
    let settled = |lead_word| Decision { row, proposal: None, way_out: String::new(), lead_word, zero_commit: zero, confirms: false, project: project.as_deref().map(str::to_owned), self_close: None };
    if !needs_lead {
        return Ok(settled(None));
    }
    let same_project = |pending: &Value| {
        match (pending.get("project").and_then(Value::as_str), project.as_deref()) {
            (Some(held), Some(_)) => custodyserve::project_key(t.root(), Some(held)).as_ref() == project.as_ref(),
            _ => pending.get("project") == Some(&json!(project)),
        }
    };
    // A project move cannot transfer a proposal or leave the new lead unable to receive one.
    let mut prior = prior.filter(|pending| same_project(pending));
    if let Some(pending) = prior {
        let held = pending.get("reason").and_then(Value::as_str).unwrap_or_default();
        let proposer = pending.get("by").and_then(Value::as_str);
        if held == reason {
            if is_lead { return Ok(Decision { confirms: true, ..settled(None) }); }
            // Reuse the original timestamp so both ledgers recognize a retry as unchanged. The proposer's own repeat with
            // other flags is a correction of them.
            if proposer.is_some_and(|who| same_seat(who, by, &seat_aliases)) && !flags.is_empty() && pending.get("flags").and_then(Value::as_array) != Some(&flags) { prior = None; }
        } else if !is_lead && project.is_some() && proposer.is_some_and(|who| same_seat(who, by, &seat_aliases)) {
            // Correct, never confirm. Both writers append the proved replacement after checking the
            // original row under lock, preserving the earlier proposal in the same ledger's history.
            prior = None;
        } else {
            return Err(format!(
                "a different close proposal is pending from {}, and only the project lead's close with that proposal's exact reason ends it; {}",
                proposer.unwrap_or("an unnamed seat"), way_out(row, project.as_deref(), &team, pending)
            ));
        }
    } else if is_lead {
        // A proposal would only ask this same seat for this same call again: nobody else reads it in between.
        let lacked: Vec<&str> = [(!commitproof::has_close_scope(row), "scope"), (!complete, "criterion"), (chat_met, "trunk commit")]
            .into_iter().filter_map(|(lacks, what)| lacks.then_some(what)).collect();
        return Ok(settled((!lacked.is_empty()).then(|| json!({"by": by, "lacked": lacked, "at": super::now()}))));
    }
    let proposal = prior.cloned().unwrap_or_else(|| {
        let now = super::now();
        let mut fresh = json!({"reason": reason, "by": by, "project": project, "at": now});
        if !flags.is_empty() { fresh["flags"] = json!(flags); }
        // The seat's lists leave the row out until this moment unless somebody answers first (fleetd-bones
        // `awaiting_close_confirmation`). A correction keeps the bound it replaces: new words are not an answer.
        if st.close_hold_h > 0.0 {
            let standing = row.get("close_proposal").and_then(|p| p.get("hold_until")).and_then(Value::as_f64).filter(|t| *t > now);
            fresh["hold_until"] = json!(standing.unwrap_or(now + st.close_hold_h * 3600.0));
        }
        fresh
    });
    let way_out = way_out(row, project.as_deref(), &team, &proposal);
    Ok(Decision { row, proposal: Some(proposal), way_out, lead_word: None, zero_commit: zero, confirms: false, project: project.clone(), self_close: None })
}
