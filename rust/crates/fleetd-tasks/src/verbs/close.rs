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
    pub expert_confirm: Option<Value>,
    pub look: Option<Value>,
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
         No longer needed, so not done: the project's lead ends it with fleet step {id} --abandon 'WHY'. \
         One of the four ends, each as one whole command: fab task close {id} '<trunk sha>', fab task close {id} 'duplicate-of task/N', fab task close {id} 'owner-withdrawn \"<quote>\"', fab task close {id} 'measured chat:ROW <job id or file>'"
    )
}

pub(super) fn owed_close(row: &Row, got: &Map<String, Value>, note: &str) -> Option<String> {
    let probe = row.get("intent").and_then(Value::as_str).and_then(fleetd_infra::intent::read) == Some("probe");
    let verdict_owed = probe && super::verdict_of(got).is_none();
    // A close that cites no commit owes evidence: a scoped trunk commit (the sha beside the id), or an end no commit
    // proves. A note already carrying a commit-shaped token, or one of the fixed zero-commit ends, owes none.
    let own = own_words(row, note);
    let cited = text::cited(&own);
    let sha = cited.first().map(String::as_str);
    let evidence_owed = sha.is_none() && !cites_chat(note);
    if !verdict_owed && !evidence_owed {
        return None;
    }
    let mut owed: Vec<String> = Vec::new();
    if verdict_owed {
        owed.push("its verdict: what it learned (--learned WORDS) and the end date it promised (--ended DATE), never product credit".into());
    }
    if evidence_owed {
        owed.push("evidence: a scoped trunk commit (the sha beside the id), or an end no commit proves".into());
    }
    let tail = verdict_owed.then_some("--learned WORDS --ended DATE");
    Some(format!(
        "this close on {} owes {}. {} {}",
        s(row, "id"),
        owed.join("; and "),
        other_ends(s(row, "id")),
        ready_command(row, sha, tail),
    ))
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

pub(crate) fn self_closeable(global: &std::path::Path, row: &Row) -> bool {
    let Ok(st) = Settings::load(global) else { return false };
    if !st.seat_closes_own {
        return false;
    }
    let criteria = row.get("criteria").and_then(Value::as_array);
    let complete = criteria.is_some_and(|items| !items.is_empty() && items.iter().all(|item| {
        item.as_str().is_some_and(|s| !s.trim().is_empty())
    }));
    if !complete || !commitproof::has_close_scope(row) {
        return false;
    }
    let label = crate::resident::ownerwait::Knobs::of(&crate::resident::values(global)).label;
    if crate::resident::ownerwait::is_owner_ask(row, &label) {
        return false;
    }
    let owners = crate::owner::owner_names(&st);
    if crate::resident::lookrun::is_owner_row(row, &owners) || names_owner_words_record(row, &owners) {
        return false;
    }
    if fleetd_infra::owner_wait::marked_waits_on_owner(&Value::Object(row.clone())) {
        return false;
    }
    if crate::secondtime::opened_here(row)
        || row.get(crate::secondtime::FIELD).and_then(Value::as_object).is_some_and(|m| !m.is_empty())
    {
        return false;
    }
    let project = custodyserve::project_key(global, tagged_project(row));
    let chat_dir = fleetd_chat::store::resolve_chat_store(global, None).chat_dir;
    let call = super::selfclose::Call {
        root: global,
        chat_dir,
        row,
        git_timeout: st.git_timeout,
        cited: Vec::new(),
        repo: None,
        cause: None,
        project: project.as_deref(),
        union_fab_home: &st.union_fab_home,
        inline_seen: None,
        allow_not_seen_event: false,
    };
    matches!(super::selfclose::judge(&call), Some(Ok(_)))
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

/// Whether a pending close proposal's `reason` still satisfies `row`'s current `criteria` under the
/// same citation rules `decide` enforces (`cites` over each normalized criterion for commit and
/// `met-by` closes; `duplicate-of`, `owner-withdrawn`, and `measured` never cite criteria).
pub(crate) fn reason_matches_criteria(row: &Row, reason: &str) -> bool {
    let reason = normalized(reason);
    let criteria: Vec<String> = row
        .get("criteria")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(normalized)
        .filter(|c| !c.is_empty())
        .collect();
    if criteria.is_empty() {
        return true;
    }
    if let Some(evidence) = reason.strip_prefix("met-by").filter(|_| cites_chat(&reason)) {
        let quoted = evidence.trim_start().split_once(' ').map_or("", |(_, q)| q);
        return criteria.iter().all(|c| cites(quoted, c));
    }
    if reason.starts_with("duplicate-of ")
        || reason.starts_with("owner-withdrawn \"")
        || reason == "measured"
        || reason.starts_with("measured ")
    {
        return true;
    }
    criteria.iter().all(|c| cites(&reason, c))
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

pub(super) fn first_close_sha(chat_dir: &std::path::Path, words: &str) -> Option<String> {
    let tokens = text::cited(words);
    if tokens.is_empty() {
        return None;
    }
    let chat_tokens = commitproof::chat_row_tokens(chat_dir, &tokens);
    tokens.into_iter().find(|tok| !chat_tokens.contains(tok))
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

/// Read `seat`'s record from `state_root/seats`, falling back to `global_dir/seats`, without writing.
fn peek_seat_record(t: &Tasks, seat: &str) -> Option<Map<String, Value>> {
    let state_root = t.seat_domain().state_root;
    let at = |base: &std::path::Path| {
        let dir = base.join("seats");
        fleetd_seats::record::Register::new(dir.clone(), dir).peek_map(seat).ok().flatten()
    };
    at(&state_root).or_else(|| (state_root != t.root()).then(|| at(t.root())).flatten())
}

fn lead_is_stopped(
    t: &Tasks,
    lead: &str,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> bool {
    let mut names = vec![lead.to_owned()];
    if let Some(current) = seat_aliases.get(&lead.to_ascii_lowercase()) {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(current)) {
            names.push(current.clone());
        }
    }
    let now = super::now();
    for name in &names {
        if peek_seat_record(t, name).is_some_and(|rec| fleetd_seats::handstop::said(t.root(), &rec, now).is_some()) {
            return true;
        }
        let rest = fleetd_seats::wake::read::rest_record(t.root(), name);
        if fleetd_seats::wake::policy::rests(&rest, now) {
            return true;
        }
        if let Some(state) = t.seat_state(name) {
            if fleetd_seats::state::proven_stopped(&state)
                || crate::handoff::UNTAKEN_STATES.contains(&state.as_str())
                || state.eq_ignore_ascii_case(fleetd_seats::state::FROZEN)
            {
                return true;
            }
        }
    }
    false
}

/// Normalized lowercase model family for `seat`, from the authored team first then the seat register.
/// Fail-closed: returns `None` when unknown.
fn seat_family(
    t: &Tasks,
    team: Option<&Team>,
    seat: &str,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    if let Some(tm) = team {
        if let Some(fam) = tm.members.iter().find_map(|m| {
            m["seat"].as_str().filter(|s| same_seat(s, seat, seat_aliases))?;
            m["family"].as_str().map(str::trim).filter(|f| !f.is_empty()).map(str::to_ascii_lowercase)
        }) {
            return Some(fam);
        }
    }
    let state_root = t.seat_domain().state_root;
    if let Some(fam) = fleetd_seats::keycheck::recorded_family(t.root(), &state_root, seat)
        .ok()
        .flatten()
        .map(|f| f.trim().to_ascii_lowercase())
        .filter(|f| !f.is_empty())
    {
        return Some(fam);
    }
    if let Some(current) = seat_aliases.get(&seat.to_ascii_lowercase()) {
        if !current.eq_ignore_ascii_case(seat) {
            return fleetd_seats::keycheck::recorded_family(t.root(), &state_root, current)
                .ok()
                .flatten()
                .map(|f| f.trim().to_ascii_lowercase())
                .filter(|f| !f.is_empty());
        }
    }
    None
}

/// Whether `by` is an expert of `project`: recorded role is `"expert"` (or authored team role `"expert"`)
/// AND `by` belongs to `project` via the authored team or its seat record's `project` field.
fn is_project_expert(
    t: &Tasks,
    project: Option<&str>,
    team: Option<&Team>,
    by: &str,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> bool {
    let Some(proj) = project else { return false };
    let rec = peek_seat_record(t, by);
    let role_is_expert = rec.as_ref().and_then(fleetd_seats::keycheck::role_word).as_deref() == Some("expert")
        || team.is_some_and(|tm| {
            tm.members.iter().any(|m| {
                m["seat"].as_str().is_some_and(|s| same_seat(s, by, seat_aliases))
                    && m["role"].as_str().is_some_and(|r| r.eq_ignore_ascii_case("expert"))
            })
        });
    if !role_is_expert {
        return false;
    }
    let in_team = team.is_some_and(|tm| {
        tm.members.iter().any(|m| m["seat"].as_str().is_some_and(|s| same_seat(s, by, seat_aliases)))
    });
    if in_team {
        return true;
    }
    rec.as_ref()
        .and_then(|r| r.get("project"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .and_then(|p| custodyserve::project_key(t.root(), Some(p)))
        .as_deref()
        == Some(proj)
}

const RESTRICTED_DANGER_KINDS: [&str; 6] = ["money", "login", "deletes", "secret", "secrets", "one_way_migration"];

pub(crate) fn restricted_label(word: &str) -> bool {
    let low = word.trim().to_ascii_lowercase();
    let stripped = low.strip_prefix("danger:").unwrap_or(&low);
    matches!(
        stripped,
        "money"
            | "login"
            | "logins"
            | "deletion"
            | "deletes"
            | "delete"
            | "secret"
            | "secrets"
            | "one_way_migration"
            | "one-way-migration"
            | "owner-wish"
            | "owner_wish"
            | "wish"
    )
}

fn has_word_bounded(low: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = low.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = low[from..].find(needle) {
        let at = from + rel;
        let end = at + needle.len();
        from = end;
        let left_ok = at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
        let right_ok = end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

/// Whether `low` cites a word-bounded `record`/`records` followed on the same line by an 8-hex prefix or UUID
/// (never a 12+/40-hex commit SHA or hyphenated `-record`).
fn has_record_uuid_token(low: &str) -> bool {
    let bytes = low.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = low[from..].find("record") {
        let at = from + rel;
        let mut i = at + "record".len();
        from = i;
        let left_ok = at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || matches!(bytes[at - 1], b'_' | b'-'));
        if !left_ok {
            continue;
        }
        if i < bytes.len() && bytes[i] == b's' {
            i += 1;
        }
        if i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            continue;
        }
        let sep_start = i;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b':' {
            i += 1;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
        }
        if i == sep_start {
            continue;
        }
        if i + 8 > bytes.len() || !bytes[i..i + 8].iter().all(u8::is_ascii_hexdigit) {
            continue;
        }
        let after = i + 8;
        let exact_8 = after == bytes.len() || !(bytes[after].is_ascii_hexdigit() || bytes[after] == b'-');
        let uuid_dash = after + 5 <= bytes.len()
            && bytes[after] == b'-'
            && bytes[after + 1..after + 5].iter().all(u8::is_ascii_hexdigit);
        if exact_8 || uuid_dash {
            return true;
        }
    }
    false
}

/// Whether `text` names a record of the owner's words (e.g. `owner-words`, `owner-words.jsonl`,
/// `owner-asks.jsonl`, `his-asks.jsonl`, `owner-record:...`, `owner-directive:...`, an `owner:<id>`
/// record token with >= 4 id chars and no space after `:`, or `<owner_name> ... record(s) <8hex|uuid>`).
fn text_names_owner_words_record(text: &str, owners: &[String]) -> bool {
    let low = text.to_ascii_lowercase();
    for needle in [
        "owner-words",
        "owner_words",
        "owner-asks.jsonl",
        "his-asks.jsonl",
        "owner-record:",
        "owner_record:",
        "owner-directive:",
        "owner_directive:",
    ] {
        if low.contains(needle) {
            return true;
        }
    }
    let bytes = low.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = low[from..].find("owner:") {
        let at = from + rel;
        let tail = at + "owner:".len();
        from = tail;
        let left_ok = at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
        if !left_ok {
            continue;
        }
        let id_len = bytes[tail..]
            .iter()
            .take_while(|&&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            .count();
        if id_len >= 4 {
            return true;
        }
    }
    has_record_uuid_token(&low)
        && owners
            .iter()
            .map(|o| o.trim().to_ascii_lowercase())
            .any(|o| has_word_bounded(&low, &o))
}

pub(crate) fn names_owner_words_record(row: &Row, owners: &[String]) -> bool {
    if row
        .get("goal")
        .and_then(|g| g.get("words_ref"))
        .and_then(Value::as_str)
        .is_some_and(|w| !w.trim().is_empty())
    {
        return true;
    }
    if let Some(refs) = row.get("refs").and_then(Value::as_array) {
        for r in refs.iter().filter_map(Value::as_str).map(str::trim) {
            let low = r.to_ascii_lowercase();
            let has_prefix = ["owner:", "owner-words:", "owner_words:", "owner-record:", "owner_record:", "owner-directive:", "owner_directive:"]
                .iter()
                .any(|p| low.strip_prefix(p).is_some_and(|rest| !rest.trim().is_empty()));
            if has_prefix || text_names_owner_words_record(r, owners) {
                return true;
            }
        }
    }
    for key in ["title", "next", "note", "criterion"] {
        if row
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|text| text_names_owner_words_record(text, owners))
        {
            return true;
        }
    }
    row.get("criteria")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|text| text_names_owner_words_record(text, owners))
}

/// Collect `(kind, glob_pattern)` for money, login, deletes, and one_way_migration from `land.risky_paths`
/// and `land.next.projects` for `project`.
fn restricted_danger_patterns(root: &std::path::Path, project: Option<&str>) -> Vec<(String, String)> {
    let vals = crate::resident::values_arc(root);
    let mut out = Vec::new();
    if let Some(arr) = vals.get("land.risky_paths").and_then(Value::as_array) {
        for word in arr.iter().filter_map(Value::as_str) {
            if let Some((kind, pat)) = word.split_once('=') {
                let kind = kind.trim().to_ascii_lowercase();
                let pat = pat.trim();
                if RESTRICTED_DANGER_KINDS.contains(&kind.as_str()) && !pat.is_empty() {
                    out.push((kind, pat.to_owned()));
                }
            }
        }
    }
    let next_projects = vals.get("land.next.projects").cloned().or_else(|| {
        fleetd_store::settings::catalog::Catalog::shipped_merged_arcs()
            .0
            .default_of("land.next.projects")
            .map(fleetd_store::settings::val::to_serde)
    });
    let proj_key = project.and_then(|p| custodyserve::project_key(root, Some(p)));
    if let Some(arr) = next_projects.as_ref().and_then(Value::as_array) {
        for entry in arr.iter().filter_map(Value::as_str) {
            let Some((name, raw_json)) = entry.split_once('=') else { continue };
            let name = name.trim();
            let name_key = custodyserve::project_key(root, Some(name));
            let matches_proj = project.is_some_and(|p| p.eq_ignore_ascii_case(name))
                || (proj_key.is_some() && proj_key == name_key);
            if !matches_proj {
                continue;
            }
            let Ok(doc) = serde_json::from_str::<Value>(raw_json) else { continue };
            let Some(dangers) = doc.get("dangers").and_then(Value::as_object) else { continue };
            for kind in RESTRICTED_DANGER_KINDS {
                if let Some(pats) = dangers.get(kind).and_then(Value::as_array) {
                    for pat in pats.iter().filter_map(Value::as_str).map(str::trim).filter(|p| !p.is_empty()) {
                        out.push((kind.to_owned(), pat.to_owned()));
                    }
                }
            }
        }
    }
    out
}

/// Map a tier word from `token-board/tier-table.json` or a seat record to tier 1 or tier 2.
fn tier_word_is_1_or_2(word: &str) -> Option<&'static str> {
    match word.trim().to_ascii_lowercase().as_str() {
        "paced" | "tier1" | "tier-1" | "1" => Some("tier1"),
        "scheduled" | "tier2" | "tier-2" | "2" => Some("tier2"),
        _ => None,
    }
}

fn seat_tier_1_or_2(
    t: &Tasks,
    team: Option<&Team>,
    seat: &str,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> Option<&'static str> {
    let rec = peek_seat_record(t, seat).or_else(|| {
        seat_aliases
            .get(&seat.to_ascii_lowercase())
            .filter(|cur| !cur.eq_ignore_ascii_case(seat))
            .and_then(|cur| peek_seat_record(t, cur))
    });
    let tier_path = t.root().join("token-board").join("tier-table.json");
    let tier_table_present = !matches!(std::fs::symlink_metadata(&tier_path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if tier_table_present {
        let table = fleetd_seats::tiers::load_tier_table_shared(t.root());
        let mut owned_fams: Vec<String> = Vec::new();
        if let Some(r) = rec.as_ref() {
            for k in ["cli", "family", "provider"] {
                if let Some(w) = r.get(k).and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty()) {
                    if !owned_fams.iter().any(|f| f.eq_ignore_ascii_case(w)) {
                        owned_fams.push(w.to_owned());
                    }
                }
            }
            if owned_fams.is_empty()
                && matches!(
                    r.get("harness").and_then(Value::as_str),
                    None | Some("claude" | fleetd_seats::recipe::CLAUDE_NATIVE)
                )
            {
                owned_fams.push("claude".to_owned());
            }
        }
        if let Some(fam) = seat_family(t, team, seat, seat_aliases) {
            if !owned_fams.iter().any(|f| f.eq_ignore_ascii_case(&fam)) {
                owned_fams.push(fam);
            }
        }
        let fam_refs: Vec<&str> = owned_fams.iter().map(String::as_str).collect();
        let found = fleetd_seats::tiers::seat_tier_from_table(&table, seat, &fam_refs).or_else(|| {
            seat_aliases
                .get(&seat.to_ascii_lowercase())
                .filter(|cur| !cur.eq_ignore_ascii_case(seat))
                .and_then(|cur| fleetd_seats::tiers::seat_tier_from_table(&table, cur, &fam_refs))
        });
        return found.and_then(tier_word_is_1_or_2);
    }
    if let Some(explicit) = rec
        .as_ref()
        .and_then(|r| r.get("tier"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|w| !w.is_empty())
    {
        return tier_word_is_1_or_2(explicit);
    }
    let fam = seat_family(t, team, seat, seat_aliases)?;
    let vals = crate::resident::values_arc(t.root());
    let words = crate::brief::tier_brief_words(&vals);
    if matches!(
        crate::brief::policy_for_family(Some(&fam), &words),
        crate::brief::Policy::None | crate::brief::Policy::Say
    ) {
        return Some("tier1");
    }
    const TIER2_FAMS: [&str; 7] = ["devin", "grok", "cursor", "zai", "glm", "opencode-go", "ocgo"];
    if TIER2_FAMS.iter().any(|p| {
        fam == *p
            || fam
                .strip_prefix(p)
                .and_then(|rest| rest.chars().next())
                .is_some_and(|c| matches!(c, '-' | '_') || c.is_ascii_digit())
    }) {
        return Some("tier2");
    }
    None
}

/// Whether `by` belongs to `project` (authored team, caller project_id, or seat record's `project` field).
fn in_row_project(
    t: &Tasks,
    project: Option<&str>,
    team: Option<&Team>,
    caller: &Caller,
    by: &str,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> bool {
    let Some(proj) = project else { return false };
    if team.is_some_and(|tm| tm.members.iter().any(|m| m["seat"].as_str().is_some_and(|s| same_seat(s, by, seat_aliases)))) {
        return true;
    }
    if custodyserve::project_key(t.root(), caller.project_id).as_deref() == Some(proj) {
        return true;
    }
    peek_seat_record(t, by)
        .and_then(|r| r.get("project").and_then(Value::as_str).map(str::to_owned))
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .and_then(|p| custodyserve::project_key(t.root(), Some(&p)))
        .as_deref()
        == Some(proj)
}

/// Build the `closed.look` stamp for a provisional / self-close: `"looked"` if another model family already
/// has a proved `SEEN:` standing on the row after `seen_floor` (and no `look_event` is owed), otherwise
/// `"ended, look owed"` with a 1-day due (or 30-day event window when waiting on a `NOT SEEN because:` event).
#[allow(clippy::too_many_arguments)]
fn make_look_stamp(
    t: &Tasks,
    team: Option<&Team>,
    row: &Row,
    by: &str,
    owner: &str,
    tier: Option<&str>,
    seen_floor: f64,
    look_event: Option<&str>,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> Value {
    let closer_fam = seat_family(t, team, by, seat_aliases);
    let owner_fam = (!owner.is_empty() && !owner.eq_ignore_ascii_case("unowned"))
        .then(|| seat_family(t, team, owner, seat_aliases))
        .flatten();
    let other_seen = if look_event.is_some() {
        None
    } else {
        closer_fam.as_deref().and_then(|cf| {
            crate::resident::liveseen::other_family_seen_since(row, seen_floor, |who| {
                if same_seat(who, by, seat_aliases) {
                    return false;
                }
                seat_family(t, team, who, seat_aliases).is_some_and(|wf| {
                    !fleetd_infra::seatfamily::same_eyes(&wf, cf)
                        && owner_fam.as_deref().is_none_or(|of| !fleetd_infra::seatfamily::same_eyes(&wf, of))
                })
            })
        })
    };
    if let Some((other_by, other_at)) = other_seen {
        let mut stamp = json!({
            "state": "looked",
            "by": by,
            "looked_by": other_by,
            "looked_at": other_at,
        });
        if let Some(cf) = closer_fam {
            stamp["family"] = json!(cf);
        }
        if let Some(tr) = tier {
            stamp["tier"] = json!(tr);
        }
        return stamp;
    }
    let now = super::now();
    let window = if look_event.is_some() {
        crate::close_proposal::EVENT_LOOK_DROP_S
    } else {
        crate::close_proposal::LOOK_WINDOW_S
    };
    let mut stamp = json!({
        "state": crate::close_proposal::ENDED_LOOK_OWED,
        "by": by,
        "at": now,
        "due_by": now + window,
    });
    if let Some(ev) = look_event {
        stamp["look_event"] = json!(ev);
    }
    if let Some(cf) = closer_fam {
        stamp["family"] = json!(cf);
    }
    if let Some(tr) = tier {
        stamp["tier"] = json!(tr);
    }
    if let Some(look_spec) = row.get("look").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        stamp["look"] = json!(look_spec);
    }
    if let Some(must) = row.get("look_must").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        stamp["look_must"] = json!(must);
    }
    stamp
}

/// Precompute cross-family look context for a comment on a closed `"ended, look owed"` row (outside writer lock).
pub(super) fn look_check_for(t: &Tasks, row: &Row, by: &str) -> crate::close_proposal::LookCheck {
    let seat_aliases = fleetd_seats::record::current_names(t.root());
    let project = custodyserve::project_key(t.root(), tagged_project(row));
    let team = project
        .as_deref()
        .and_then(|key| {
            let policy = fleetd_seats::team::home_policy(t.root()).ok()?;
            fleetd_seats::team::team_of(t.root(), key, &policy).ok().flatten()
        });
    let team_ref = team.as_ref();
    let closer_by = row
        .get("closed")
        .and_then(|c| c.get("by"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let closer_fam = row
        .get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("family"))
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .filter(|f| !f.is_empty())
        .or_else(|| (!closer_by.is_empty()).then(|| seat_family(t, team_ref, closer_by, &seat_aliases)).flatten());
    let looker_family = seat_family(t, team_ref, by, &seat_aliases);
    let other_family = !closer_by.is_empty()
        && !same_seat(closer_by, by, &seat_aliases)
        && matches!(
            (closer_fam.as_deref(), looker_family.as_deref()),
            (Some(cf), Some(lf)) if !fleetd_infra::seatfamily::same_eyes(cf, lf)
        );
    crate::close_proposal::LookCheck { looker_family, other_family }
}

/// The proved commits and every other commit the close's words cite: only the first is the proof, but money, a login or
/// a deletion in a later one waits for a look too.
fn with_cited(proved: &[String], words: &str) -> Vec<String> {
    let mut all = proved.to_vec();
    all.extend(text::cited(words).into_iter().filter(|sha| !proved.contains(sha)));
    all
}

fn restricted_wait_reason(
    t: &Tasks,
    st: &Settings,
    row: &Row,
    project: Option<&str>,
    shas: &[String],
    repo: Option<&std::path::Path>,
    git: &crate::git::Git,
) -> Option<String> {
    let vals = crate::resident::values_arc(t.root());
    let ask_label = crate::resident::ownerwait::Knobs::of(&vals).label;
    if crate::resident::ownerwait::is_owner_ask(row, &ask_label) {
        return Some(format!("row carries `{ask_label}` (wish of the owner)"));
    }
    let owners = crate::owner::owner_names(st);
    if crate::resident::lookrun::is_owner_row(row, &owners) {
        return Some("row belongs to the owner (wish of the owner)".into());
    }
    if fleetd_infra::owner_wait::marked_waits_on_owner(&Value::Object(row.clone())) {
        return Some("row waits on the owner".into());
    }
    if crate::secondtime::opened_here(row)
        || row.get(crate::secondtime::FIELD).and_then(Value::as_object).is_some_and(|m| !m.is_empty())
    {
        return Some("row is a second-time wish of the owner".into());
    }
    if names_owner_words_record(row, &owners) {
        return Some("row names a record of the owner's words (wish of the owner)".into());
    }
    for key in ["labels", "dangers"] {
        if let Some(items) = row.get(key).and_then(Value::as_array) {
            for word in items.iter().filter_map(Value::as_str) {
                if restricted_label(word) {
                    return Some(format!("row is marked `{}`", word.trim()));
                }
            }
        }
    }
    let mut check_shas: Vec<String> = shas.to_vec();
    if let Some((_, own_sha)) = crate::finished::trunk_commit(row) {
        if !check_shas.iter().any(|s| s == own_sha) {
            check_shas.push(own_sha.to_owned());
        }
    }
    if !check_shas.is_empty() {
        let doc = crate::workgc::land_doc_for(t.root());
        if doc.unreadable {
            return Some("land record is unreadable (cannot prove absence of money/logins/deletion dangers)".into());
        }
        for (tip, entry) in &doc.rows {
            let commit_str = entry.get("commit").and_then(Value::as_str).unwrap_or("");
            let matches_sha = check_shas.iter().any(|sha| {
                tip == sha || commit_str == sha || tip.starts_with(sha) || sha.starts_with(tip.as_str())
                    || (!commit_str.is_empty() && (commit_str.starts_with(sha) || sha.starts_with(commit_str)))
            });
            if !matches_sha {
                continue;
            }
            if let Some(dangers) = entry.get("dangers").and_then(Value::as_array) {
                for d in dangers.iter().filter_map(Value::as_str) {
                    if RESTRICTED_DANGER_KINDS.contains(&d) {
                        return Some(format!("landed commit carries `{d}` danger"));
                    }
                }
            }
        }
    }
    let patterns = restricted_danger_patterns(t.root(), project);
    if !patterns.is_empty() {
        let mut paths: Vec<String> = row
            .get("refs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|p| {
                p.contains('/')
                    && !p.contains("://")
                    && !["lane/", "task/", "goal/", "waits:", "claimed:"].iter().any(|pre| p.starts_with(pre))
            })
            .map(str::to_owned)
            .collect();
        if let Some(r) = repo {
            for sha in shas {
                let ran = git.run(r, &["diff-tree", "--no-commit-id", "--name-only", "-r", "-m", "--first-parent", sha]);
                if ran.ok() {
                    for line in ran.out.lines().map(str::trim).filter(|l| !l.is_empty()) {
                        if !paths.iter().any(|p| p == line) {
                            paths.push(line.to_owned());
                        }
                    }
                }
            }
        }
        for path in &paths {
            for (kind, pat) in &patterns {
                if fleetd_infra::glob::glob_matches(path, pat) {
                    return Some(format!("touches `{kind}` path `{path}`"));
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn try_expert_confirm(
    t: &Tasks,
    st: &Settings,
    row: &Row,
    project: Option<&str>,
    team: Option<&Team>,
    lead_seat: &str,
    by: &str,
    owner: &str,
    proposer: Option<&str>,
    zero: bool,
    complete: bool,
    words: &str,
    got: &Map<String, Value>,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> Result<Value, String> {
    let proj = project.ok_or_else(|| "this row names no registered project, so no project expert may confirm it".to_owned())?;
    if !is_project_expert(t, Some(proj), team, by, seat_aliases) {
        return Err(format!("only another expert of {proj} may confirm while lead {lead_seat} is stopped ({by} is not a recorded expert of {proj})"));
    }
    if (!owner.is_empty() && !owner.eq_ignore_ascii_case("unowned") && same_seat(owner, by, seat_aliases))
        || proposer.is_some_and(|p| same_seat(p, by, seat_aliases))
    {
        return Err(format!("a second expert must confirm while lead {lead_seat} is stopped; {by} cannot confirm its own row or proposal"));
    }
    let closer_fam = seat_family(t, team, by, seat_aliases)
        .ok_or_else(|| format!("{by}'s model family is UNKNOWN, so cross-family confirmation cannot be proved"))?;
    let mut origin_seats: Vec<&str> = Vec::new();
    if !owner.is_empty() && !owner.eq_ignore_ascii_case("unowned") {
        origin_seats.push(owner);
    }
    if let Some(prop) = proposer.filter(|p| !p.trim().is_empty()) {
        if !origin_seats.iter().any(|o| same_seat(o, prop, seat_aliases)) {
            origin_seats.push(prop);
        }
    }
    if origin_seats.is_empty() {
        return Err("cannot prove cross-family confirmation: the row names no author or proposer".into());
    }
    let mut origin_families: Vec<String> = Vec::new();
    for seat in &origin_seats {
        let fam = seat_family(t, team, seat, seat_aliases)
            .ok_or_else(|| format!("{seat}'s model family is UNKNOWN, so cross-family confirmation cannot be proved"))?;
        if fam == closer_fam {
            return Err(format!(
                "second expert {by} ({closer_fam}) is from the same model family as {seat} ({fam}); another family is required"
            ));
        }
        if !origin_families.contains(&fam) {
            origin_families.push(fam);
        }
    }
    if zero || !complete {
        return Err("second-expert confirmation requires a live commit SHA and every done criterion quoted verbatim".into());
    }
    let live_proof = super::selfclose::verify_live(&super::selfclose::Call {
        root: t.root(),
        chat_dir: t.chat_dir(),
        row,
        git_timeout: st.git_timeout,
        cited: first_close_sha(&t.chat_dir(), words).into_iter().collect(),
        repo: super::flag(got, "repo"),
        cause: super::flag(got, "cause"),
        project: Some(proj),
        union_fab_home: &st.union_fab_home,
        inline_seen: None,
        allow_not_seen_event: false,
    })
    .map_err(|why| format!("cannot confirm close without live SHA: {why}"))?;
    let git = crate::git::Git { timeout: st.git_timeout };
    if let Some(why) = restricted_wait_reason(t, st, row, Some(proj), &with_cited(&live_proof.shas, words), Some(&live_proof.repo), &git) {
        return Err(format!("this row still waits for the lead/owner ({why})"));
    }
    let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
    let seen_floor = live_proof.since.max(closed_at);
    let Some((seen_by, seen_at)) = crate::resident::liveseen::other_family_seen_since(row, seen_floor, |who| {
        seat_family(t, team, who, seat_aliases).is_some_and(|fam| !origin_families.contains(&fam))
    }) else {
        return Err("no proved look (SEEN) by another model family stands on the row since the commit went live".into());
    };
    Ok(json!({
        "by": by,
        "family": closer_fam,
        "lead": lead_seat,
        "sha": live_proof.shas[0],
        "shas": live_proof.shas,
        "live": live_proof.live,
        "seen_by": seen_by,
        "seen_at": seen_at,
    }))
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
    let owner = crate::record::owner_of(row);
    let is_owner = !owner.is_empty() && !owner.eq_ignore_ascii_case("unowned") && same_seat(owner, by, &seat_aliases);
    let is_integrator = !st.integrator_seat.is_empty() && same_seat(&st.integrator_seat, by, &seat_aliases);
    let supersedes_proposal = |pending: &Value| {
        (is_owner || is_lead || is_integrator)
            && !owner.is_empty()
            && !owner.eq_ignore_ascii_case("unowned")
            && pending.get("at").and_then(Value::as_f64).is_some_and(|at| {
                crate::resident::liveseen::owner_seen_since(row, owner, at, &seat_aliases).is_some()
            })
    };
    let own_seat = st.seat_closes_own && !is_lead && is_owner;
    let owner_ask = st.seat_closes_own && !is_lead && {
        let label = crate::resident::ownerwait::Knobs::of(&crate::resident::values(t.root())).label;
        crate::resident::ownerwait::is_owner_ask(row, &label)
    };
    let git = crate::git::Git { timeout: st.git_timeout };
    let team_ref = team.as_ref().ok().and_then(Option::as_ref);
    let mut restricted_reason = (!is_lead)
        .then(|| restricted_wait_reason(t, st, row, project.as_deref(), &[], None, &git))
        .flatten();
    let words = own_words(row, note);
    let other_proposal = row.get("close_proposal").is_some_and(|pending| {
        if supersedes_proposal(pending) {
            return false;
        }
        let same_proj = match (pending.get("project").and_then(Value::as_str), project.as_deref()) {
            (Some(held), Some(_)) => custodyserve::project_key(t.root(), Some(held)).as_ref() == project.as_ref(),
            _ => pending.get("project") == Some(&json!(project)),
        };
        let same_by = pending.get("by").and_then(Value::as_str).is_some_and(|who| same_seat(who, by, &seat_aliases));
        !(same_proj && same_by)
    });
    if own_seat && !owner_ask && restricted_reason.is_none() && !other_proposal && complete && !zero_reason(note) && commitproof::has_close_scope(row) {
        let tier = seat_tier_1_or_2(t, team_ref, by, &seat_aliases);
        let judged = super::selfclose::judge(&super::selfclose::Call {
            root: t.root(),
            chat_dir: t.chat_dir(),
            row,
            git_timeout: st.git_timeout,
            cited: first_close_sha(&t.chat_dir(), &words).into_iter().collect(),
            repo: super::flag(got, "repo"),
            cause: super::flag(got, "cause"),
            project: project.as_deref(),
            union_fab_home: &st.union_fab_home,
            inline_seen: Some((by, note)),
            allow_not_seen_event: tier.is_some(),
        });
        if let Some(judged) = judged {
            let judged = judged?;
            if let Some(why) = restricted_wait_reason(t, st, row, project.as_deref(), &with_cited(&judged.shas, &words), Some(&judged.repo), &git) {
                restricted_reason = Some(why);
            } else {
                let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
                let look = make_look_stamp(t, team_ref, row, by, owner, tier, judged.since.max(closed_at), judged.look_event.as_deref(), &seat_aliases);
                return Ok(Decision {
                    row,
                    proposal: None,
                    way_out: String::new(),
                    lead_word: None,
                    zero_commit: false,
                    confirms: false,
                    project,
                    self_close: Some(judged.value),
                    expert_confirm: None,
                    look: Some(look),
                });
            }
        }
    }
    // `measured` and `met-by` declare the close has no trunk commit, so their note is read by the zero-commit door even
    // when it carries a commit-shaped token: the typed chat receipt is filtered there, and a bare hex that
    // is not a posted chat row is refused by the evidence check, never mistaken for a commit claim.
    let zero = cites_chat(&reason) || !text::commit_cited(&own_words(row, note));
    let chat_met = zero && reason.starts_with("met-by ");
    if zero {
        if !runs { zero_commit(t, st, row, &reason)?; }
        if chat_met && own_seat && !owner_ask && restricted_reason.is_none() && !other_proposal && complete {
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
                    expert_confirm: None,
                    look: None,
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
        if !is_lead && !owner_ask && restricted_reason.is_none() && complete && in_row_project(t, project.as_deref(), team_ref, caller, by, &seat_aliases) {
            if let Some(tier) = seat_tier_1_or_2(t, team_ref, by, &seat_aliases) {
                if let Some(live_res) = super::selfclose::verify_live_if_estate(&super::selfclose::Call {
                    root: t.root(),
                    chat_dir: t.chat_dir(),
                    row,
                    git_timeout: st.git_timeout,
                    cited: first_close_sha(&t.chat_dir(), &words).into_iter().collect(),
                    repo: super::flag(got, "repo"),
                    cause: super::flag(got, "cause"),
                    project: project.as_deref(),
                    union_fab_home: &st.union_fab_home,
                    inline_seen: Some((by, note)),
                    allow_not_seen_event: true,
                }) {
                    let live_proof = live_res?;
                    if let Some(why) = restricted_wait_reason(t, st, row, project.as_deref(), &with_cited(&live_proof.shas, &words), Some(&live_proof.repo), &git) {
                        restricted_reason = Some(why);
                    } else {
                        let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
                        let seen_floor = live_proof.since.max(closed_at);
                        let (sc, look_event) = if let Some((seen_by, seen_at)) = super::selfclose::seen_since_or_inline(row, seen_floor, Some((by, note))) {
                            (
                                json!({
                                    "sha": live_proof.shas[0],
                                    "shas": live_proof.shas,
                                    "live": live_proof.live,
                                    "seen_by": seen_by,
                                    "seen_at": seen_at,
                                    "tier": tier,
                                }),
                                None,
                            )
                        } else if let Some((ns_by, ns_at, event)) = crate::resident::liveseen::not_seen_event_since(row, seen_floor) {
                            (
                                json!({
                                    "sha": live_proof.shas[0],
                                    "shas": live_proof.shas,
                                    "live": live_proof.live,
                                    "not_seen_by": ns_by,
                                    "not_seen_at": ns_at,
                                    "look_event": event,
                                    "tier": tier,
                                }),
                                Some(event),
                            )
                        } else {
                            let lack = text::seen_tail(note)
                                .and_then(|tail| crate::resident::liveseen::seen_lack(row, tail))
                                .or_else(|| crate::resident::liveseen::specific_seen_lack_since(row, seen_floor))
                                .unwrap_or("a SEEN with what you typed and what came back, written since that version went live");
                            return Err(format!("{} is not closed, missing: {lack}", s(row, "id")));
                        };
                        let look = make_look_stamp(t, team_ref, row, by, owner, Some(tier), seen_floor, look_event.as_deref(), &seat_aliases);
                        return Ok(Decision {
                            row,
                            proposal: None,
                            way_out: String::new(),
                            lead_word: None,
                            zero_commit: false,
                            confirms: row.contains_key("close_proposal"),
                            project,
                            self_close: Some(sc),
                            expert_confirm: None,
                            look: Some(look),
                        });
                    }
                }
            }
        }
    }
    let seated = team_ref.is_some_and(|team| {
        team.members.iter().any(|m| m["seat"].as_str().is_some_and(|seat| same_seat(seat, by, &seat_aliases)))
    });
    let member = seated || (project.is_some() && project == custodyserve::project_key(t.root(), caller.project_id));
    let prior = row.get("close_proposal");
    let prior_blocks = prior.is_some_and(|pending| {
        !(supersedes_proposal(pending) && pending.get("reason").and_then(Value::as_str).unwrap_or_default() != reason)
    });
    let tier_path = t.root().join("token-board").join("tier-table.json");
    let tier_table_present = !matches!(std::fs::symlink_metadata(&tier_path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    let live_estate = fleetd_seats::duty::live_release_commit(t.root()).is_some();
    let tier = (!is_lead && (tier_table_present || live_estate))
        .then(|| seat_tier_1_or_2(t, team_ref, by, &seat_aliases))
        .flatten();
    let tier_blocked = !is_lead && !zero && (tier_table_present || live_estate) && tier.is_none();
    let scope_needed = !commitproof::has_close_scope(row) && !(zero && tier.is_some());
    let needs_lead = !member || !complete || scope_needed || prior_blocks || chat_met || owner_ask || restricted_reason.is_some() || tier_blocked;
    let settled = |lead_word| Decision { row, proposal: None, way_out: String::new(), lead_word, zero_commit: zero, confirms: false, project: project.as_deref().map(str::to_owned), self_close: None, expert_confirm: None, look: None };
    if !needs_lead {
        let look = tier.map(|tr| {
            let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
            make_look_stamp(t, team_ref, row, by, owner, Some(tr), closed_at, None, &seat_aliases)
        });
        return Ok(Decision { look, ..settled(None) });
    }
    let same_project = |pending: &Value| {
        match (pending.get("project").and_then(Value::as_str), project.as_deref()) {
            (Some(held), Some(_)) => custodyserve::project_key(t.root(), Some(held)).as_ref() == project.as_ref(),
            _ => pending.get("project") == Some(&json!(project)),
        }
    };
    let stopped_lead = lead.as_deref().filter(|l| lead_is_stopped(t, l, &seat_aliases));
    // A project move cannot transfer a proposal or leave the new lead unable to receive one.
    let mut prior = prior.filter(|pending| same_project(pending));
    if let Some(pending) = prior {
        let held = pending.get("reason").and_then(Value::as_str).unwrap_or_default();
        let proposer = pending.get("by").and_then(Value::as_str);
        if held == reason {
            if is_lead { return Ok(Decision { confirms: true, ..settled(None) }); }
            if let Some(lead_seat) = stopped_lead {
                if !proposer.is_some_and(|who| same_seat(who, by, &seat_aliases)) {
                    let confirm = try_expert_confirm(
                        t, st, row, project.as_deref(), team_ref, lead_seat, by, owner, proposer, zero, complete, &words, got, &seat_aliases,
                    )?;
                    return Ok(Decision { confirms: true, expert_confirm: Some(confirm), ..settled(None) });
                }
            }
            // Reuse the original timestamp so both ledgers recognize a retry as unchanged. The proposer's own repeat with
            // other flags is a correction of them.
            if proposer.is_some_and(|who| same_seat(who, by, &seat_aliases)) && !flags.is_empty() && pending.get("flags").and_then(Value::as_array) != Some(&flags) { prior = None; }
        } else if !is_lead && project.is_some() && proposer.is_some_and(|who| same_seat(who, by, &seat_aliases)) {
            // Correct, never confirm. Both writers append the proved replacement after checking the
            // original row under lock, preserving the earlier proposal in the same ledger's history.
            prior = None;
        } else if supersedes_proposal(pending) {
            if is_lead {
                let lacked: Vec<&str> = [(!commitproof::has_close_scope(row), "scope"), (!complete, "criterion"), (chat_met, "trunk commit")]
                    .into_iter().filter_map(|(lacks, what)| lacks.then_some(what)).collect();
                return Ok(settled((!lacked.is_empty()).then(|| json!({"by": by, "lacked": lacked, "at": super::now()}))));
            }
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
    } else if let Some(lead_seat) = stopped_lead {
        if !is_owner && is_project_expert(t, project.as_deref(), team_ref, by, &seat_aliases) {
            if let Ok(confirm) = try_expert_confirm(
                t, st, row, project.as_deref(), team_ref, lead_seat, by, owner, None, zero, complete, &words, got, &seat_aliases,
            ) {
                return Ok(Decision { confirms: true, expert_confirm: Some(confirm), ..settled(None) });
            }
        }
    }
    let proposal = prior.cloned().unwrap_or_else(|| {
        let now = super::now();
        let mut fresh = json!({"reason": reason, "by": by, "project": project, "at": now});
        if !flags.is_empty() { fresh["flags"] = json!(flags); }
        if let Some(why) = restricted_reason.as_deref() {
            fresh["look_first"] = json!(true);
            fresh["wait_reason"] = json!(why);
        }
        // The seat's lists leave the row out until this moment unless somebody answers first (fleetd-bones
        // `awaiting_close_confirmation`). A correction keeps the bound it replaces: new words are not an answer.
        if st.close_hold_h > 0.0 {
            let standing = row.get("close_proposal").and_then(|p| p.get("hold_until")).and_then(Value::as_f64).filter(|t| *t > now);
            fresh["hold_until"] = json!(standing.unwrap_or(now + st.close_hold_h * 3600.0));
        }
        fresh
    });
    let way_out = way_out(row, project.as_deref(), &team, &proposal);
    Ok(Decision { row, proposal: Some(proposal), way_out, lead_word: None, zero_commit: zero, confirms: false, project: project.clone(), self_close: None, expert_confirm: None, look: None })
}
