//! Decide before taking either ledger's writer lock. A proposal is not an observation:
//! recording one must not clear a QA hold or grant credit for seeing a change work.
use super::{fold_verdict, full_task_id, s, tagged_project, Caller, Row, Settings, Tasks};
use crate::{commitproof, custodyserve, text};
use fleetd_bones::seat_passes::lifecycle::same_seat;
use fleetd_chat::meld::block::shlex_quote;
use fleetd_seats::team::Team;
use serde_json::{json, Map, Value};

pub(crate) struct Decision<'a> {
    pub row: &'a Row,
    pub proposal: Option<Value>,
    /// Who can confirm `proposal` and the command that does it ([`way_out`]); empty when there is none.
    pub way_out: String,
    /// The lead closed first on a row that needs the lead's confirmation: who, and what the row lacked. The close writes it
    /// as `closed_on_lead_word`, so closes that no second seat read can be counted.
    pub lead_word: Option<Value>,
    pub zero_commit: bool,
    pub confirms: bool,
    pub project: Option<String>,
    pub self_close: Option<Value>,
    pub expert_confirm: Option<Value>,
    pub look: Option<Value>,
}

impl Decision<'_> {
    /// Whether a QA hold has nothing left to ask: the lead's word ended a proposal (`confirms`), or this close cites no
    /// commit and the door has checked it: `met-by` (a chat row met the criterion), or a second-time row's answers
    /// (`second_time_runs`). A land that the row or its words cite does not ask for a commit's `observed`.
    pub fn checked(&self, note: &str) -> bool {
        let note = normalized(note);
        let answered = crate::secondtime::opened_here(self.row) && !note.starts_with("duplicate-of ");
        self.confirms || (self.zero_commit && (note.starts_with("met-by ") || answered))
    }

    pub fn check(&self, current: &Row, relinked: bool) -> Result<(), String> {
        // union::relinked resolves these two links in the read view, not in the locked ledger.
        // Neither is an input to close proof. Compare every other field, including the revision.
        let same = |(key, value): (&String, &Value)| {
            current.get(key).is_some_and(|v| v == value || (relinked && matches!(key.as_str(), "continues" | "order")))
        };
        let mark = crate::resident::liveseen::CLOSE_IS_THE_CHANGE;
        let fields = |row: &Map<String, Value>| row.len() - usize::from(row.contains_key(mark));
        if fields(self.row) != fields(current) || !self.row.iter().all(|field| field.0 == mark || same(field)) {
            return Err("task changed during close proof; read the current row and retry".into());
        }
        Ok(())
    }
}

/// A `measured` close's evidence: the row's work ran a measurement, never a trunk commit, so the fixed reason `measured` cites what the measurement left — a POSTED chat row (the results post a room holds, written `chat:ID` the way `fleet chat read` prints it) plus the job id or file it ran or wrote.
fn measured(t: &Tasks, evidence: &str) -> Result<(), String> {
    let chat_dir = t.chat_dir();
    let posted = crate::commitproof::chat_row_tokens(&chat_dir, &text::hex_ids(evidence));
    if posted.is_empty() {
        return Err("a measured close cites a posted chat row id — the chat:ID `fleet chat read` prints — that a room holds; this note names none that does".into());
    }
    let pointers = text::job_or_file_tokens(evidence);
    if pointers.is_empty() {
        return Err("a measured close also names the job id or file the measurement ran or wrote".into());
    }
    for id in &posted {
        let Ok((row, _)) = crate::goalcriteria::locate_chat_row(t, id, "a measured close") else { continue };
        let Some(text_of_row) = row.get("text").and_then(Value::as_str) else { continue };
        if !text::job_or_file_in(text_of_row, &pointers) {
            return Err(format!("chat row {id} does not name {}; it begins: {}", pointers.join(", "), text::cut(text_of_row, 80)));
        }
    }
    Ok(())
}

/// A `met-by` close's evidence: a criterion can be met in a room, with no commit and nothing measured, so the fixed reason
/// `met-by` cites the chat row that met it. The row must be posted, and later than the
/// task. The door cannot judge what the row says, so `decide` always asks the project's lead to confirm it.
fn met_by(t: &Tasks, row: &Row, evidence: &str) -> Result<(), String> {
    let cited = evidence.split_once(' ').map_or(evidence, |(id, _)| id);
    let id = cited.strip_prefix("chat:").unwrap_or(cited);
    if !fleetd_chat::render::is_row_id(id) {
        return Err("a met-by close names a chat row id first: met-by chat:ROW".into());
    }
    if criteria_of(row).is_empty() {
        return Err(format!(
            "a task with no done criterion has none a chat row could have met; end {} as no longer needed instead: fleet step {} --abandon WHY",
            s(row, "id"),
            s(row, "id"),
        ));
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

/// What a probe row's close owes when it carries no verdict.
pub(super) const PROBE_VERDICT_OWED: &str =
    "a probe row closes on its verdict: cite what it learned (--learned) and the end date it promised (--ended), never product credit";

/// [`cites_chat`] of a note as typed.
pub(super) fn zero_cites_chat(note: &str) -> bool {
    cites_chat(&normalized(note))
}

/// Whether `note` is a zero-commit reason, by its words alone: what an idempotent retry of a saved close asks.
pub(crate) fn zero_reason(note: &str) -> bool {
    let reason = normalized(note);
    cites_chat(&reason) || reason.starts_with("duplicate-of ") || reason.starts_with("owner-withdrawn \"")
}

/// Abandonment is not another close: keep the lead's way out beside the single Ready command.
pub(super) fn abandon_hint(id: &str) -> String {
    format!("No longer needed, so not done: the project's lead ends it with fleet step {id} --abandon 'WHY'.")
}

pub(super) fn other_ends(id: &str) -> String {
    let abandon = abandon_hint(id);
    format!(
        "A criterion met by a chat row, not a commit: fab task close {id} 'met-by chat:ROW', which the project's lead confirms. \
         {abandon} \
         One of the four ends, each as one whole command: fab task close {id} '<trunk sha>', fab task close {id} 'duplicate-of task/N', fab task close {id} 'owner-withdrawn \"<quote>\"', fab task close {id} 'measured chat:ROW <job id or file>'"
    )
}

pub(super) fn refusal_tail(got: &Map<String, Value>, probe: bool) -> Option<String> {
    let mut flags = Vec::new();
    for super::Opt(name, key, ..) in super::fenced_opts("close").0 {
        if *key == "because" || (*key == "cause" && super::close_cause_refusal(super::flag(got, key)).is_some()) {
            continue;
        }
        match got.get(*key) {
            Some(Value::Bool(true)) => flags.push((*name).to_owned()),
            Some(Value::String(value)) if !value.trim().is_empty() => flags.push(format!("{name} {}", shlex_quote(value))),
            _ if probe && *key == "learned" => flags.push("--learned WORDS".into()),
            _ if probe && *key == "ended" => flags.push("--ended DATE".into()),
            _ => {}
        }
    }
    (!flags.is_empty()).then(|| flags.join(" "))
}

/// A rejected inline look is a hole to fill, not evidence to paste back. No claim about
/// a missing inline look: the row may already have a proved look, or close without one.
pub(super) fn refusal_note<'a>(row: &Row, note: &'a str, why: &mut String) -> &'a str {
    if let Some(lack) = text::seen_tail(note).and_then(|tail| crate::resident::liveseen::seen_lack(row, tail)) {
        if !why.contains(lack) {
            why.push_str(&format!(" Also: {lack}."));
        }
        return "";
    }
    note
}

pub(super) fn owed_close(t: &Tasks, row: &Row, got: &Map<String, Value>, note: &str, extra: &str) -> String {
    let mut why = PROBE_VERDICT_OWED.to_owned();
    if let Some(Err((fault, _))) = parse_owner_withdrawn(&normalized(note)) {
        why.push_str(&format!("; {fault}"));
    }
    let sha = first_close_sha(&t.chat_dir(), &own_words(row, note));
    let zero = zero_reason(note);
    if !zero && sha.is_none() {
        why.push_str("; evidence: a scoped trunk commit (FULL-SHA), or an end no commit proves (met-by chat:ROW, measured, duplicate-of or owner-withdrawn)");
    }
    why.push('.');
    why.push_str(extra);
    let note = if zero { note } else { refusal_note(row, note, &mut why) };
    let ready = ready_for_note(row, note, sha.as_deref(), refusal_tail(got, true).as_deref());
    format!("{why} {ready}")
}

#[derive(Clone, Copy, Default)]
pub(super) enum Gate {
    #[default]
    Arguments,
    Validation,
    Probe,
    NoCommit,
    Proof,
    Writer,
}

impl Gate {
    pub(super) fn record(self, t: &Tasks, verb: &str, args: &[String], by: Option<&str>) {
        let why = match self {
            Self::Arguments => "arguments",
            Self::Validation => "validation",
            Self::Probe => "probe verdict",
            Self::NoCommit => "no verified commit",
            Self::Proof => "commit-citation proof",
            Self::Writer => "writer",
        };
        // Only close expands its coverage. Observations keep their existing citation refusals.
        let form = match verb {
            "close" => close_form(args),
            "observed" if matches!(self, Self::NoCommit | Self::Proof) => "observed",
            _ => return,
        };
        let Some(by) = by else { return };
        let Ok(st) = Settings::load(t.root()) else { return };
        // Before parsing, even the first word may be private text. Only a canonical task/N survives.
        let id = args.first().and_then(|id| super::task_number(id)).map(|n| format!("task/{n}"));
        crate::places::log(
            &t.root().join(&st.task_refusal_ledger_file),
            &json!({"at": crate::clock::now(), "ok": false, "door": "task", "verb": verb, "row": id, "by": by, "why": why, "form": form}),
        );
    }
}

/// The first evidence spelling before close_words normalizes aliases. Never return an argument.
fn close_form(args: &[String]) -> &'static str {
    let mut form = if args.len() <= 1 { "bare" } else { "positional" };
    for word in args.iter().take_while(|w| *w != "--") {
        match word.split('=').next().unwrap_or_default() {
            "--sha" => return "sha",
            "--ref" => return "ref",
            "--note" => return "note",
            "--comment" => return "comment",
            "--because" => return "because",
            "--repo" | "--learned" | "--ended" | "--cause" | "--open-children-stay" => (),
            flag if flag.starts_with('-') => form = "other-option",
            _ => (),
        }
    }
    form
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
    let seen = text::seen_tail(note).unwrap_or(SEEN_BLANK);
    ready_command(row, sha, Some(seen), tail)
}

/// What a close of a row without a done criterion owes first, and the call that gives it. It holds a `Ready: ` of its
/// own, so no refused close is offered behind it.
fn criterion_way_on(root: &std::path::Path, st: &Settings, row: &Row, by: &str) -> String {
    let id = s(row, "id");
    let who = if crate::update::may_correct(root, st, row, by) { "" } else { " (its owner, its project's lead or the integrator may)" };
    format!("{id} says no done criterion, so nothing was proposed or closed. State it first{who}, then run the same close again. Ready: fab task update {id} --criterion 'WHAT DONE IS' --because 'none was stated at filing'")
}

/// The SEEN a ready line leaves for the closer to fill. Run as printed it counts as no look (`liveseen::seen_lack`).
pub(super) const SEEN_BLANK: &str = "SEEN: I ran \"...\", it said \"...\"";

pub(super) fn citation_way_on(root: &std::path::Path, st: &Settings, row: &Row, by: &str, note: &str, sha: Option<&str>, why: &str, tail: Option<&str>) -> Option<String> {
    if why.contains(" is not on the trunk: ") {
        return Some(format!("Land it first (fleet land enter) and run the same close, or cite the commit that is on the trunk. {}", ready_for_note(row, note, None, tail)));
    }
    let changed = why.split_once("; it changed ")?.1;
    let first = &changed[..changed.find(", ").into_iter().chain(changed.find(". ")).chain(changed.find("; ")).min().unwrap_or(changed.len())];
    let other = "If the commit is the wrong one, cite the right one.";
    if first == "no file" {
        return Some(format!("{other} {}", ready_for_note(row, note, None, tail)));
    }
    let who = if crate::update::may_correct(root, st, row, by) { "" } else { " (its owner, its project's lead or the integrator may correct it)" };
    let again = ready_for_note(row, note, sha, tail);
    Some(format!(
        "If the row names the wrong path{who}: fab task update {} --ref {} --because 'WHY', then: {}. {other}",
        s(row, "id"), shlex_quote(first), again.strip_prefix("Ready: ").unwrap_or(&again)
    ))
}

pub(crate) fn ready_command(row: &Row, sha: Option<&str>, seen: Option<&str>, tail: Option<&str>) -> String {
    let mut words: Vec<String> = vec!["fab".into(), "task".into(), "close".into(), s(row, "id").into(),
        sha.unwrap_or("FULL-SHA").to_owned()];
    words.extend(seen.map(shlex_quote));
    words.extend(tail.map(str::to_owned));
    format!("Ready: {}", words.join(" "))
}

pub(crate) fn close_row_gates(t: &Tasks, global: &std::path::Path, st: &Settings, row: &Row) -> bool {
    if !st.seat_closes_own {
        return false;
    }
    let criteria = row.get("criteria").and_then(Value::as_array);
    let complete = criteria.is_some_and(|items| !items.is_empty() && items.iter().all(|item| {
        item.as_str().is_some_and(|s| !s.trim().is_empty())
    }));
    if !complete || !commitproof::has_close_scope(global, st, row, None, None) {
        return false;
    }
    let label = crate::resident::ownerwait::Knobs::of(&crate::resident::values(global)).label;
    if crate::resident::ownerwait::is_owner_ask(row, &label) {
        return false;
    }
    let owners = crate::owner::owner_names(st);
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
    // The close door's own restricted-wait gate: a restricted label/danger, a close proposal that asks a look first,
    // or a landed commit carrying a money/login/deletion danger. The offer must mirror the door, so a row the door
    // would hold out for any of these is never offered a close.
    let project = custodyserve::project_key(global, tagged_project(row));
    if restricted_wait_reason(t, st, row, project.as_deref(), &[], None, &crate::git::Git { timeout: st.git_timeout })
        .is_some()
    {
        return false;
    }
    true
}

pub(crate) fn self_closeable(global: &std::path::Path, row: &Row) -> bool {
    let Ok(st) = Settings::load(global) else { return false };
    let t = Tasks::open(global);
    if !close_row_gates(&t, global, &st, row) {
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
        project: project.as_deref(),
        union_fab_home: &st.union_fab_home,
        inline_seen: None,
        allow_not_seen_event: false,
    };
    matches!(super::selfclose::judge(&call), Some(Ok(_)))
}

const FALSE_ALARM_REFUSAL_HEAD: &str =
    "a wrong alarm is a probe defect — never explain it away with a zero-commit close";

const FALSE_ALARM_PHRASES: &[&str] = &[
    "false alarm",
    "false positive",
    "false red",
    "no action owed",
    "nothing to act on",
    "explained away",
    "spurious alarm",
    "spurious alert",
    "benign alarm",
    "benign alert",
    "wrong alarm",
    "alarm is wrong",
    "alarm was wrong",
    "alert is wrong",
    "alert was wrong",
    "no action needed",
    "no action required",
];

/// Whether `row` is an incident/alarm row (matches `fleetd-housekeeping::incidents` `[incident <id>] RED:` /
/// `incident: <id>` title shapes, `incident` / `alarm` / `alert` labels or `incident:` / `alarm:` / `alert:`
/// prefixes, or word-bounded `incident` / `alarm` / `alert` in the title).
fn is_incident_row(row: &Row) -> bool {
    let has_tag = |raw: &str| {
        let low = raw.trim().to_ascii_lowercase();
        matches!(low.as_str(), "incident" | "alarm" | "alert")
            || low.starts_with("incident:")
            || low.starts_with("alarm:")
            || low.starts_with("alert:")
    };
    if row.get("labels").and_then(Value::as_array).is_some_and(|ls| ls.iter().filter_map(Value::as_str).any(has_tag)) {
        return true;
    }
    if row.get("cause").and_then(Value::as_str).is_some_and(has_tag) {
        return true;
    }
    row.get("title").and_then(Value::as_str).is_some_and(|title| {
        let low = title.to_ascii_lowercase();
        has_word_bounded(&low, "incident") || has_word_bounded(&low, "alarm") || has_word_bounded(&low, "alert")
    })
}

fn explains_alarm_away(words: &str) -> bool {
    let mut norm = String::with_capacity(words.len());
    let mut prev_space = false;
    for ch in words.chars() {
        if ch.is_ascii_whitespace() || ch == '-' {
            if !prev_space {
                norm.push(' ');
                prev_space = true;
            }
        } else {
            norm.push(ch.to_ascii_lowercase());
            prev_space = false;
        }
    }
    FALSE_ALARM_PHRASES.iter().any(|phrase| has_word_bounded(&norm, phrase))
}

fn cites_other_task(words: &str, self_id: &str) -> bool {
    let low = words.to_ascii_lowercase();
    let bytes = low.as_bytes();
    let self_low = self_id.trim().to_ascii_lowercase();
    let self_num = self_low.strip_prefix("task/").and_then(|d| d.parse::<u64>().ok());
    let mut from = 0usize;
    while let Some(rel) = low[from..].find("task/") {
        let at = from + rel;
        let start = at + "task/".len();
        from = start;
        let left_ok = at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
        if !left_ok {
            continue;
        }
        let digits_len = bytes[start..].iter().take_while(|b| b.is_ascii_digit()).count();
        if digits_len == 0 {
            continue;
        }
        let end = start + digits_len;
        let right_ok = end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if !right_ok {
            continue;
        }
        let digits = &low[start..end];
        if let Ok(num) = digits.parse::<u64>() {
            if num > 0 && Some(num) != self_num && format!("task/{digits}") != self_low {
                return true;
            }
        }
    }
    false
}

pub(super) fn false_alarm_refusal(row: &Row, note: &str, zero: bool) -> Option<String> {
    if !zero || !is_incident_row(row) {
        return None;
    }
    let reason = normalized(note);
    let id = s(row, "id");
    let valid_dup = reason
        .strip_prefix("duplicate-of ")
        .is_some_and(|target| full_task_id(target) && target != id && !target.starts_with("goal/"));
    if valid_dup || is_owner_withdrawn(&reason) {
        return None;
    }
    let own = own_words(row, note);
    if !explains_alarm_away(&own) || cites_other_task(&own, id) {
        return None;
    }
    Some(format!(
        "{FALSE_ALARM_REFUSAL_HEAD} on {id}. Fix the probe and cite its commit SHA, or file a probe-defect task and cite task/<N> (not {id}) in the close note."
    ))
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
    if let Some(why) = false_alarm_refusal(row, reason, true) {
        return Err(why);
    }
    if reason == "measured" || reason.starts_with("measured ") {
        return measured(t, &own_words(row, &reason["measured".len()..]));
    }
    if let Some(evidence) = reason.strip_prefix("met-by").filter(|_| cites_chat(reason)) {
        return met_by(t, row, evidence.trim_start());
    }
    Err(format!("a close needs a scoped trunk commit, duplicate-of <other task id>, owner-withdrawn \"<quote>\", or measured <chat row id> <job id or file>. For a criterion met by a chat row, use met-by chat:ROW. {}", abandon_hint(s(row, "id"))))
}

use fleetd_seats::pytext::one_line as normalized;

fn cites(note: &str, criterion: &str) -> bool {
    note.match_indices(criterion).any(|(at, _)| {
        let word = |c: char| c.is_alphanumeric() || c == '_';
        !note[..at].ends_with(word) && !note[at + criterion.len()..].starts_with(word)
    })
}

/// The row's done criteria as they read now, blank ones left out.
pub(super) fn criteria_of(row: &Row) -> Vec<String> {
    row.get("criteria").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .map(normalized).filter(|c| !c.is_empty()).collect()
}

/// Whether a pending proposal made with `reason` was judged against the criteria, so a change to them ends it.
/// `duplicate-of`, `owner-withdrawn` and `measured` closes never were.
pub(crate) fn weighed_criteria(reason: &str) -> bool {
    let reason = normalized(reason);
    !zero_reason(&reason) || reason.starts_with("met-by ")
}

pub(super) fn criteria_said(row: &Row, by: &str, note: &str) -> (Vec<String>, String) {
    let criteria = criteria_of(row);
    let mut words = note.to_lowercase();
    for comment in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        if comment.get("by").and_then(Value::as_str) == Some(by) {
            words.push(' ');
            words.push_str(&comment.get("text").and_then(Value::as_str).unwrap_or("").to_lowercase());
        }
    }
    let (mut said, mut unspoken) = (String::new(), String::new());
    for (n, criterion) in criteria.iter().enumerate() {
        let clauses: Vec<&str> = criterion.split(';').map(str::trim).filter(|c| !c.is_empty()).collect();
        for clause in &clauses {
            said.push_str(&format!("\n  criterion {}: {clause}", n + 1));
            let low = clause.to_lowercase();
            let mut named = low.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| w.chars().count() >= 4).peekable();
            if clauses.len() > 1 && named.peek().is_some() && !named.any(|word| cites(&words, word)) {
                unspoken.push_str(&format!("\n  NOTE: your words name nothing of: \"{clause}\""));
            }
        }
    }
    said.push_str(&unspoken);
    (criteria, said)
}

/// `note` without the row's own criteria, which a closer may still quote: a hash inside a criterion ("red at <sha>, green at the tip") is the row's word, and read as the closer's citation it refused every close of that row.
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
pub(crate) fn way_out(root: &std::path::Path, row: &Row, project: Option<&str>, team: &Result<Option<Team>, String>, proposal: &Value) -> String {
    let id = s(row, "id");
    let Some(project) = project else {
        return format!("this row names no registered project, so nobody can confirm it; name one: fab task update {id} --project NAME --because TEXT");
    };
    let team = match team {
        Ok(team) => team.as_ref(),
        Err(why) => return format!("who belongs to {project} is UNKNOWN: {why}"),
    };
    match team.and_then(Team::lead) {
        Some(lead) => {
            let flags: Vec<&str> = proposal["flags"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let reason = proposal["reason"].as_str().unwrap_or("");
            let repo = flags.iter().position(|f| *f == "--repo").and_then(|at| flags.get(at + 1)).copied();
            let cited = (!zero_reason(reason))
                .then(|| first_close_sha(&fleetd_chat::store::resolve_chat_store(root, None).chat_dir, &own_words(row, reason)))
                .flatten();
            if let Some(why) = cited.and_then(|sha| super::selfclose::unfit(root, row, repo, &[&sha])) {
                return format!("{} in it: {why}. Its proposer replaces it with another commit, or {lead} ends the row", super::selfclose::NO_COMMIT);
            }
            let mut printed: Vec<&str> = Vec::with_capacity(flags.len());
            let mut skip_value = false;
            for flag in &flags {
                if skip_value { skip_value = false; continue; }
                if *flag == "--because" { skip_value = true; continue; }
                printed.push(flag);
            }
            let words: Vec<String> = printed.into_iter().chain(proposal["reason"].as_str()).map(shlex_quote).collect();
            // An expert's confirm owes its own look on the row first: a SEEN typed into the close reads as another proposal.
            let look = if proposal["reason"].as_str().is_some_and(|r| r.starts_with("duplicate-of ")) { String::new() } else {
                format!("; an expert who is not {lead} writes its look first, fab task comment {id} 'SEEN: I ran \"<what you typed>\", it said \"<what came back>\"', then")
            };
            format!("another expert of {project} (of another family, or {lead}) confirms it{look} with this command:\nfab task close {id} {}", words.join(" "))
        }
        None => format!(
            "{project} has no registered lead, so nobody can confirm it; the owner's Team tab or a seat holding {} names one: \
             fleet team set {project} --expect {} --add SEAT:lead:FAMILY --reason TEXT --apply",
            fleetd_seats::team::TEAM_GRANT, team.map_or(0, |t| t.v)
        ),
    }
}

pub(super) fn live_wait(root: &std::path::Path, row: &Row, proposal: &Value, chat_dir: &std::path::Path, git_timeout: std::time::Duration) -> Option<(String, String)> {
    let flags = proposal["flags"].as_array();
    let repo = flags.and_then(|flags| flags.iter().position(|f| f.as_str() == Some("--repo")).and_then(|at| flags.get(at + 1)).and_then(Value::as_str));
    let sha = first_close_sha(chat_dir, &own_words(row, proposal["reason"].as_str().unwrap_or("")))?;
    super::selfclose::waits_live(root, row, repo, &sha, git_timeout)
}

/// How the land meter words a trunk commit that reverts work and names a row: the evidence line's middle, after the commit
/// and the branch it reached.
pub const REVERT_WORDS: &str = " as a revert and its message names ";

pub(crate) fn reverted(rank: &str, evidence: &str) -> bool {
    rank == "measured" && evidence.contains(REVERT_WORDS)
}

pub(super) fn dropped_by_shape(row: &Row, note: &str) -> Option<String> {
    let target = normalized(note).strip_prefix("duplicate-of ")?.trim().to_owned();
    let ids = crate::brief::stored_same_shape(row)?;
    let named = ids
        .split(',')
        .map(|id| id.trim())
        .any(|id| !id.is_empty() && id == target.as_str());
    named.then(|| format!("same shape: {ids}"))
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

/// An answer starts with the verdict and gives its evidence, not merely a mention of the verdict.
fn case_answer(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let mut words = lower.split_whitespace();
    match words.next() {
        Some("mended" | "cured") => {
            let mut sha = words.next();
            if matches!(sha, Some("by" | "in")) {
                sha = words.next();
            }
            sha.is_some_and(|token| {
                let id = token.trim_end_matches(['.', ',', ':', ';']);
                (7..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
            })
        }
        Some("small" | "small,") => words.next() == Some("because") && words.any(|w| w.contains(char::is_alphanumeric)),
        _ => false,
    }
}

pub(super) fn open_cases(row: &Row) -> Vec<String> {
    let mut open: Vec<(&str, &str)> = Vec::new();
    for comment in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        let text = comment.get("text").and_then(Value::as_str).unwrap_or("").split("Answer:").next().unwrap_or("");
        if !text.contains("CASE ") && case_answer(text) {
            open.clear();
            continue;
        }
        for line in text.lines() {
            let Some((sha, what)) = line.trim_start().strip_prefix("CASE ").and_then(|s| s.split_once(':')) else { continue };
            if sha.len() < 7 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
            let what = what.trim();
            if case_answer(what) {
                open.retain(|(id, _)| !id.eq_ignore_ascii_case(sha));
            } else if !what.starts_with("none stands") {
                // A status reply is not another finding. Distinct findings on one commit still stand separately.
                let status = what.to_ascii_lowercase();
                if (status.starts_with("not mended") || status.starts_with("not cured"))
                    && open.iter().any(|(id, _)| id.eq_ignore_ascii_case(sha))
                {
                    continue;
                }
                open.push((sha, what));
            }
        }
    }
    open.into_iter()
        .map(|(sha, what)| format!("CASE {sha} stands: {}. Mended SHA, or small because?", text::clip(what, 200).trim_end_matches('.')))
        .collect()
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

pub(super) fn faults_the_note(why: &str) -> bool {
    why.ends_with(super::selfclose::BEFORE_SEEN)
        || why.starts_with("a measured close ")
        || (why.starts_with("chat row ") && why.contains(" does not name "))
        || why.starts_with(FALSE_ALARM_REFUSAL_HEAD)
}

pub(super) fn is_who_refusal(why: &str) -> bool {
    why.contains("may confirm (")
        || why.contains("cannot confirm its own row or proposal")
        || why.contains("is from the same model family as")
        || why.contains("so cross-family confirmation cannot be proved")
        || why.contains("names no registered project, so nobody may confirm it")
        // Ways that are not the refused command again: somebody else's close, a comment first, or the row's own end.
        || why.contains(" the project's lead closes it")
        || why.contains("no proved look (SEEN)")
        || why.contains(super::selfclose::ABANDON_WAY)
}

/// Up to 3 eligible confirmers of `proj` (tier 1/2 members or experts of another model family, or the project lead), preferring awake seats (Listening/Working, not walled/resting), with fallback to eligible seats or the project lead when none reads as awake.
#[allow(clippy::too_many_arguments)]
fn confirm_way_on(
    t: &Tasks,
    proj: &str,
    team: Option<&Team>,
    lead: Option<&str>,
    by: &str,
    owner: &str,
    proposer: Option<&str>,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> String {
    use fleetd_seats::{
        lifecycle::{read_rest, RestReading},
        state as word,
        wake::rest,
        walldoor::Door,
    };
    let mut origin_families: Vec<String> = Vec::new();
    for seat in [Some(owner), proposer].into_iter().flatten() {
        if seat.is_empty() || seat.eq_ignore_ascii_case("unowned") {
            continue;
        }
        if let Some(fam) = seat_family(t, team, seat, seat_aliases) {
            if !origin_families.iter().any(|f| fleetd_infra::seatfamily::same_eyes(f, &fam)) {
                origin_families.push(fam);
            }
        }
    }
    let mut candidates: Vec<String> = Vec::new();
    let mut push_unique = |seat: &str| {
        if !seat.is_empty() && !candidates.iter().any(|c| same_seat(c, seat, seat_aliases)) {
            candidates.push(seat.to_owned());
        }
    };
    if let Some(tm) = team {
        for m in &tm.members {
            if let Some(s) = m["seat"].as_str() {
                push_unique(s);
            }
        }
    }
    if let Some(l) = lead {
        push_unique(l);
    }
    let state_root = t.seat_domain().state_root;
    if let Ok(names) = fleetd_seats::record::Register::new(state_root.join("seats"), t.root().join("seats")).names() {
        for name in names {
            push_unique(&name);
        }
    }
    let mut eligible: Vec<String> = candidates
        .into_iter()
        .filter(|seat| {
            if same_seat(seat, by, seat_aliases) {
                return false;
            }
            if lead.is_some_and(|l| same_seat(l, seat, seat_aliases)) {
                return true;
            }
            if (!owner.is_empty() && !owner.eq_ignore_ascii_case("unowned") && same_seat(owner, seat, seat_aliases))
                || proposer.is_some_and(|p| same_seat(p, seat, seat_aliases))
            {
                return false;
            }
            if !is_project_confirmer(t, Some(proj), team, seat, seat_aliases) {
                return false;
            }
            seat_family(t, team, seat, seat_aliases).is_some_and(|fam| {
                !origin_families.iter().any(|of| fleetd_infra::seatfamily::same_eyes(&fam, of))
            })
        })
        .collect();
    eligible.sort();
    let now = super::now();
    let held = Door::new(t.root()).held_shared();
    let states = t.seat_states_batch(&eligible);
    let is_resting_or_walled = |seat: &str| -> bool {
        if held.as_ref().and_then(|h| Door::open_wall_in(h, seat, now)).is_some() {
            return true;
        }
        matches!(read_rest(t.root(), seat), RestReading::Read(Some(rec)) if !rest::over(&rec, now))
    };
    let mut awake: Vec<String> = eligible
        .iter()
        .filter(|seat| {
            matches!(states.get(*seat).and_then(Option::as_deref), Some(word::LISTENING | word::WORKING))
                && !is_resting_or_walled(seat)
        })
        .cloned()
        .collect();
    if !awake.is_empty() {
        awake.sort_by_key(|seat| states.get(seat).and_then(Option::as_deref) != Some(word::LISTENING));
        awake.truncate(3);
        return format!("Ask an awake eligible seat of {proj} to confirm: {}.", awake.join(", "));
    }
    let mut unheld: Vec<String> = eligible.iter().filter(|seat| !is_resting_or_walled(seat)).cloned().collect();
    let pick = if !unheld.is_empty() {
        unheld.truncate(3);
        unheld
    } else {
        eligible.truncate(3);
        eligible
    };
    if !pick.is_empty() {
        format!("Ask an eligible seat of {proj} to confirm: {}.", pick.join(", "))
    } else {
        format!("Ask {proj}'s lead or a tier 1/2 member of another model family to confirm.")
    }
}

fn is_project_confirmer(
    t: &Tasks,
    project: Option<&str>,
    team: Option<&Team>,
    by: &str,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> bool {
    let Some(proj) = project else { return false };
    let rec = peek_seat_record(t, by).or_else(|| {
        seat_aliases
            .get(&by.to_ascii_lowercase())
            .filter(|cur| !cur.eq_ignore_ascii_case(by))
            .and_then(|cur| peek_seat_record(t, cur))
    });
    let in_team = team.is_some_and(|tm| {
        tm.members.iter().any(|m| m["seat"].as_str().is_some_and(|s| same_seat(s, by, seat_aliases)))
    });
    let in_record_project = rec
        .as_ref()
        .and_then(|r| r.get("project"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .and_then(|p| custodyserve::project_key(t.root(), Some(p)))
        .as_deref()
        == Some(proj);
    if !in_team && !in_record_project {
        return false;
    }
    let role_is_expert = rec.as_ref().and_then(fleetd_seats::keycheck::role_word).as_deref() == Some("expert")
        || team.is_some_and(|tm| {
            tm.members.iter().any(|m| {
                m["seat"].as_str().is_some_and(|s| same_seat(s, by, seat_aliases))
                    && m["role"].as_str().is_some_and(|r| r.eq_ignore_ascii_case("expert"))
            })
        });
    role_is_expert || seat_tier_1_or_2(t, team, by, seat_aliases).is_some()
}

fn named_row_is_his_or_done(t: &Tasks, target: &str, by: &str, seat_aliases: &std::collections::BTreeMap<String, String>) -> bool {
    t.with_record(|r| {
        r.refresh()?;
        r.full(target)
    })
    .ok()
    .flatten()
    .is_some_and(|r| same_seat(crate::record::owner_of(&r), by, seat_aliases) || crate::record::closed(&r) || r.get("closed").is_some())
}

fn duplicate_eyes(t: &Tasks, target: &str, by: &str, owner: &str, proposer: Option<&str>, closer_fam: &str, seat_aliases: &std::collections::BTreeMap<String, String>) -> Result<(), String> {
    let own_row = !owner.is_empty() && !owner.eq_ignore_ascii_case("unowned") && same_seat(owner, by, seat_aliases);
    if own_row && named_row_is_his_or_done(t, target, by, seat_aliases) {
        return Ok(());
    }
    for seat in [Some(owner), proposer].into_iter().flatten() {
        if seat.is_empty() || seat.eq_ignore_ascii_case("unowned") {
            continue;
        }
        let Some(fam) = seat_family(t, None, seat, seat_aliases) else {
            return Err(format!("{seat}'s model family is UNKNOWN, so the second pair of eyes on a duplicate cannot be proved."));
        };
        if fleetd_infra::seatfamily::same_eyes(&fam, closer_fam) {
            return Err(format!(
                "confirmer {by} ({closer_fam}) is from the same model family as {seat} ({fam}); a duplicate still needs a second pair of eyes of another family{except}.",
                except = if own_row { ", except the row's own owner when the named row is his too or ended" } else { "" }
            ));
        }
    }
    Ok(())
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

pub(crate) fn has_word_bounded(low: &str, needle: &str) -> bool {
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
        .or_else(|| {
            seat_aliases
                .get(&by.to_ascii_lowercase())
                .filter(|cur| !cur.eq_ignore_ascii_case(by))
                .and_then(|cur| peek_seat_record(t, cur))
        })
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
pub(super) fn look_check_for(t: &Tasks, st: &Settings, row: &Row, by: &str) -> crate::close_proposal::LookCheck {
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
    let test_counts = !crate::close_proposal::is_restricted_look(row, &crate::owner::owner_names(st));
    crate::close_proposal::LookCheck { looker_family, other_family, test_counts }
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
    if row
        .get("close_proposal")
        .and_then(|p| p.get("look_first"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        let why = row
            .get("close_proposal")
            .and_then(|p| p.get("wait_reason"))
            .and_then(Value::as_str)
            .filter(|w| !w.trim().is_empty())
            .unwrap_or("pending close proposal requires a second look first");
        return Some(why.to_owned());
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
            let commit_str = &*entry.commit;
            let matches_sha = check_shas.iter().any(|sha| {
                tip == sha || commit_str == sha || tip.starts_with(sha) || sha.starts_with(tip.as_str())
                    || (!commit_str.is_empty() && (commit_str.starts_with(sha) || sha.starts_with(commit_str)))
            });
            if !matches_sha {
                continue;
            }
            if let Some(d) = entry.dangers.iter().find(|d| RESTRICTED_DANGER_KINDS.contains(&&***d)) {
                return Some(format!("landed commit carries `{d}` danger"));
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
                if !git.run(r, &["rev-parse", "--verify", "--quiet", &format!("{sha}^{{commit}}")]).ok() {
                    continue;
                }
                match commitproof::touched_files(r, sha, true, git) {
                    Ok(files) => {
                        for line in files {
                            if !paths.iter().any(|p| p == &line) {
                                paths.push(line);
                            }
                        }
                    }
                    Err(why) => return Some(format!("cannot prove what `{sha}` touched: {why}")),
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
    lead: Option<&str>,
    by: &str,
    owner: &str,
    proposer: Option<&str>,
    zero: bool,
    complete: bool,
    legacy: bool,
    duplicate: Option<&str>,
    words: &str,
    got: &Map<String, Value>,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> Result<Value, String> {
    let proj = project.ok_or_else(|| "this row names no registered project, so nobody may confirm it".to_owned())?;
    let next_who = || confirm_way_on(t, proj, team, lead, by, owner, proposer, seat_aliases);
    if !is_project_confirmer(t, Some(proj), team, by, seat_aliases) {
        return Err(format!(
            "only a tier 1/2 member or expert of {proj} may confirm ({by} is not a tier 1/2 member or expert of {proj}). {}",
            next_who()
        ));
    }
    let dup = match duplicate {
        Some(target) if named_row_is_his_or_done(t, target, by, seat_aliases) && same_seat(owner, by, seat_aliases) => true,
        Some(target) => {
            let closer_fam = seat_family(t, team, by, seat_aliases)
                .ok_or_else(|| format!("{by}'s model family is UNKNOWN, so cross-family confirmation cannot be proved. {}", next_who()))?;
            duplicate_eyes(t, target, by, owner, proposer, &closer_fam, seat_aliases)?;
            true
        }
        None => false,
    };
    if (!dup && !owner.is_empty() && !owner.eq_ignore_ascii_case("unowned") && same_seat(owner, by, seat_aliases))
        || proposer.is_some_and(|p| same_seat(p, by, seat_aliases))
    {
        return Err(format!(
            "another member must confirm; {by} cannot confirm its own row or proposal. {}",
            next_who()
        ));
    }
    let closer_fam = seat_family(t, team, by, seat_aliases)
        .ok_or_else(|| format!("{by}'s model family is UNKNOWN, so cross-family confirmation cannot be proved. {}", next_who()))?;
    let mut origin_seats: Vec<&str> = Vec::new();
    if !dup {
        if !owner.is_empty() && !owner.eq_ignore_ascii_case("unowned") {
            origin_seats.push(owner);
        }
        if let Some(prop) = proposer.filter(|p| !p.trim().is_empty()) {
            if !origin_seats.iter().any(|o| same_seat(o, prop, seat_aliases)) {
                origin_seats.push(prop);
            }
        }
        if origin_seats.is_empty() {
            return Err(format!(
                "cannot prove cross-family confirmation: the row names no author or proposer. {}",
                next_who()
            ));
        }
    }
    let mut origin_families: Vec<String> = Vec::new();
    for seat in &origin_seats {
        let fam = seat_family(t, team, seat, seat_aliases)
            .ok_or_else(|| format!("{seat}'s model family is UNKNOWN, so cross-family confirmation cannot be proved. {}", next_who()))?;
        if fleetd_infra::seatfamily::same_eyes(&fam, &closer_fam) {
            return Err(format!(
                "confirmer {by} ({closer_fam}) is from the same model family as {seat} ({fam}); another family is required. {}",
                next_who()
            ));
        }
        if !origin_families.contains(&fam) {
            origin_families.push(fam);
        }
    }
    if !complete && !dup && !legacy {
        return Err(criterion_way_on(t.root(), st, row, by));
    }
    let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
    let live_proof = if zero || dup {
        None
    } else {
        super::selfclose::verify_live(&super::selfclose::Call {
            root: t.root(),
            chat_dir: t.chat_dir(),
            row,
            git_timeout: st.git_timeout,
            cited: first_close_sha(&t.chat_dir(), words).into_iter().collect(),
            repo: super::flag(got, "repo"),
            project: Some(proj),
            union_fab_home: &st.union_fab_home,
            inline_seen: None,
            allow_not_seen_event: false,
        })
        .map_err(|why| {
            let why = if crate::update::may_correct(t.root(), st, row, by) {
                why
            } else {
                super::selfclose::stranger_not_live(&why)
            };
            format!("cannot confirm close without live SHA: {why}")
        })?
    };
    let seen = if dup {
        None
    } else {
        let seen_floor = live_proof.as_ref().map_or(closed_at, |p| p.since.max(closed_at));
        let mut is_other_family = |who: &str| {
            seat_family(t, team, who, seat_aliases)
                .is_some_and(|fam| !origin_families.iter().any(|of| fleetd_infra::seatfamily::same_eyes(&fam, of)))
        };
        let found = crate::resident::liveseen::other_family_seen_since(row, seen_floor, &mut is_other_family);
        let lack = crate::resident::liveseen::unproved_other_family_seen_since(row, seen_floor, &mut is_other_family)
            .map(|(by, at, why)| format!("A SEEN of another model family stands on the row but proves nothing: {by} wrote it {} — {why}. ", crate::clock::iso(at)));
        Some(found.ok_or_else(|| format!(
            "{}no proved look (SEEN) by another model family stands on the row since the commit went live. You are of another family: try it and write it with fab task comment {} 'SEEN: I ran \"<what you typed>\", it said \"<what came back>\"', then run the same close again",
            lack.unwrap_or_default(),
            s(row, "id")
        ))?)
    };
    let (seen_by, seen_at) = seen.map_or((None, None), |(by, at)| (Some(by), Some(at)));
    let mut confirm = json!({
        "by": by,
        "family": closer_fam,
        "seen_by": seen_by,
        "seen_at": seen_at,
    });
    if let Some(target) = duplicate {
        confirm["duplicate_of"] = json!(target);
    }
    if let Some(p) = live_proof {
        confirm["sha"] = json!(p.shas[0]);
        confirm["shas"] = json!(p.shas);
        confirm["live"] = json!(p.live);
    }
    if let Some(lead_seat) = lead {
        confirm["lead"] = json!(lead_seat);
    }
    Ok(confirm)
}

pub(super) struct CloseDoor<'a> {
    pub st: &'a Settings,
    pub cwd: Option<&'a str>,
    pub legacy: bool,
}

pub(super) fn decide<'a>(
    t: &Tasks, door: CloseDoor<'_>, row: &'a Row, caller: &Caller, by: &str, note: &str,
    got: &Map<String, Value>,
) -> Result<Decision<'a>, String> {
    let st = door.st;
    let cwd = door.cwd;
    let reason = normalized(note);
    let flags = flag_words(got);
    if row.get("intent").and_then(Value::as_str).and_then(fleetd_infra::intent::read) == Some("probe") && super::verdict_of(got).is_none() {
        return Err(PROBE_VERDICT_OWED.into());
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
    let scoped = commitproof::has_close_scope(t.root(), st, row, cwd, super::flag(got, "repo"));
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
    if own_seat && !owner_ask && restricted_reason.is_none() && !other_proposal && complete && !zero_reason(note) && scoped {
        let tier = seat_tier_1_or_2(t, team_ref, by, &seat_aliases);
        let judged = super::selfclose::judge(&super::selfclose::Call {
            root: t.root(),
            chat_dir: t.chat_dir(),
            row,
            git_timeout: st.git_timeout,
            cited: first_close_sha(&t.chat_dir(), &words).into_iter().collect(),
            repo: super::flag(got, "repo"),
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
    // A second-time row's answers are proof by themselves (`runs`): chat row ids in them claim no commit.
    let zero = cites_chat(&reason) || !text::commit_cited(&own_words(row, note)) || (runs && first_close_sha(&t.chat_dir(), &words).is_none());
    let chat_met = zero && reason.starts_with("met-by ");
    let dup_target = zero.then(|| reason.strip_prefix("duplicate-of ").map(str::trim)).flatten();
    if zero {
        if runs {
            if let Some(why) = false_alarm_refusal(row, &reason, true) {
                return Err(why);
            }
        } else {
            zero_commit(t, st, row, &reason)?;
        }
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
        if !is_lead && !owner_ask && restricted_reason.is_none() && complete && in_row_project(t, project.as_deref(), team_ref, caller, by, &seat_aliases) {
            let tier = seat_tier_1_or_2(t, team_ref, by, &seat_aliases);
            if tier.is_some() || is_owner {
                if let Some(live_res) = super::selfclose::verify_live_if_estate(&super::selfclose::Call {
                    root: t.root(),
                    chat_dir: t.chat_dir(),
                    row,
                    git_timeout: st.git_timeout,
                    cited: first_close_sha(&t.chat_dir(), &words).into_iter().collect(),
                    repo: super::flag(got, "repo"),
                    project: project.as_deref(),
                    union_fab_home: &st.union_fab_home,
                    inline_seen: Some((by, note)),
                    allow_not_seen_event: tier.is_some(),
                }) {
                    let live_proof = live_res?;
                    if let Some(why) = restricted_wait_reason(t, st, row, project.as_deref(), &with_cited(&live_proof.shas, &words), Some(&live_proof.repo), &git) {
                        restricted_reason = Some(why);
                    } else {
                        let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
                        let seen_floor = live_proof.since.max(closed_at);
                        let (mut sc, look_event) = if let Some((seen_by, seen_at)) = super::selfclose::seen_since_or_inline(row, seen_floor, Some((by, note))) {
                            (
                                json!({
                                    "sha": live_proof.shas[0],
                                    "shas": live_proof.shas,
                                    "live": live_proof.live,
                                    "seen_by": seen_by,
                                    "seen_at": seen_at,
                                }),
                                None,
                            )
                        } else if let Some((ns_by, ns_at, event)) = tier.and_then(|_| crate::resident::liveseen::not_seen_event_since(row, seen_floor)) {
                            (
                                json!({
                                    "sha": live_proof.shas[0],
                                    "shas": live_proof.shas,
                                    "live": live_proof.live,
                                    "not_seen_by": ns_by,
                                    "not_seen_at": ns_at,
                                    "look_event": event,
                                }),
                                Some(event),
                            )
                        } else {
                            let lack = text::seen_tail(note)
                                .and_then(|tail| crate::resident::liveseen::seen_lack(row, tail))
                                .or_else(|| crate::resident::liveseen::specific_seen_lack_since(row, seen_floor))
                                .unwrap_or("a SEEN with what you typed and what came back, written since that version went live");
                            return Err(format!(
                                "{} is not closed, missing: {lack}. {}",
                                s(row, "id"),
                                ready_command(row, live_proof.shas.first().map(String::as_str), Some(SEEN_BLANK), None),
                            ));
                        };
                        if let Some(tr) = tier {
                            sc["tier"] = json!(tr);
                        }
                        let look = make_look_stamp(t, team_ref, row, by, owner, tier, seen_floor, look_event.as_deref(), &seat_aliases);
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
    let member = in_row_project(t, project.as_deref(), team_ref, caller, by, &seat_aliases);
    let prior = row.get("close_proposal");
    let prior_blocks = prior.is_some_and(|pending| {
        is_lead || !(supersedes_proposal(pending) && pending.get("reason").and_then(Value::as_str).unwrap_or_default() != reason)
    });
    let tier_path = t.root().join("token-board").join("tier-table.json");
    let tier_table_present = !matches!(std::fs::symlink_metadata(&tier_path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    let live_estate = fleetd_seats::duty::live_release_commit(t.root()).is_some();
    let tier = (!is_lead && (tier_table_present || live_estate))
        .then(|| seat_tier_1_or_2(t, team_ref, by, &seat_aliases))
        .flatten();
    let owner_look = is_owner && !is_lead && (tier_table_present || live_estate || seat_family(t, team_ref, by, &seat_aliases).is_some());
    let tier_blocked = !is_lead && !owner_look && !zero && (tier_table_present || live_estate) && tier.is_none();
    let scope_needed = !scoped && !owner_look && tier.is_none();
    let needs_lead = !member || !complete || scope_needed || prior_blocks || chat_met || owner_ask || restricted_reason.is_some() || tier_blocked;
    let settled = |lead_word| Decision { row, proposal: None, way_out: String::new(), lead_word, zero_commit: zero, confirms: false, project: project.as_deref().map(str::to_owned), self_close: None, expert_confirm: None, look: None };
    if !needs_lead {
        let look = (tier.is_some() || owner_look).then(|| {
            let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
            make_look_stamp(t, team_ref, row, by, owner, tier, closed_at, None, &seat_aliases)
        });
        return Ok(Decision { look, ..settled(None) });
    }
    let same_project = |pending: &Value| {
        match (pending.get("project").and_then(Value::as_str), project.as_deref()) {
            (Some(held), Some(_)) => custodyserve::project_key(t.root(), Some(held)).as_ref() == project.as_ref(),
            _ => pending.get("project") == Some(&json!(project)),
        }
    };
    let mut prior = prior.filter(|pending| same_project(pending));
    if let Some(pending) = prior {
        let held = pending.get("reason").and_then(Value::as_str).unwrap_or_default();
        let proposer = pending.get("by").and_then(Value::as_str);
        if held == reason {
            if is_lead { return Ok(Decision { confirms: true, ..settled(None) }); }
            if project.is_some()
                && !proposer.is_some_and(|who| same_seat(who, by, &seat_aliases))
                && (live_estate || is_project_confirmer(t, project.as_deref(), team_ref, by, &seat_aliases))
            {
                let confirm = try_expert_confirm(
                    t, st, row, project.as_deref(), team_ref, lead.as_deref(), by, owner, proposer, zero, complete, door.legacy, dup_target, &words, got, &seat_aliases,
                )?;
                return Ok(Decision { confirms: true, expert_confirm: Some(confirm), ..settled(None) });
            }
            if proposer.is_some_and(|who| same_seat(who, by, &seat_aliases)) && !flags.is_empty() && pending.get("flags").and_then(Value::as_array) != Some(&flags) { prior = None; }
        } else if is_lead {
            let lacked: Vec<&str> = [(!scoped, "scope"), (!complete, "criterion"), (chat_met, "trunk commit")]
                .into_iter().filter_map(|(lacks, what)| lacks.then_some(what)).collect();
            return Ok(Decision {
                confirms: true,
                ..settled((!lacked.is_empty()).then(|| json!({"by": by, "lacked": lacked, "at": super::now()})))
            });
        } else if (project.is_some() && proposer.is_some_and(|who| same_seat(who, by, &seat_aliases))) || supersedes_proposal(pending) {
            prior = None;
        } else {
            return Err(format!(
                "a different close proposal is pending from {}; {}",
                proposer.unwrap_or("an unnamed seat"), way_out(t.root(), row, project.as_deref(), &team, pending)
            ));
        }
    } else if is_lead {
        let lacked: Vec<&str> = [(!scoped, "scope"), (!complete, "criterion"), (chat_met, "trunk commit")]
            .into_iter().filter_map(|(lacks, what)| lacks.then_some(what)).collect();
        return Ok(settled((!lacked.is_empty()).then(|| json!({"by": by, "lacked": lacked, "at": super::now()}))));
    } else if !is_owner && is_project_confirmer(t, project.as_deref(), team_ref, by, &seat_aliases) {
        if let Ok(confirm) = try_expert_confirm(
            t, st, row, project.as_deref(), team_ref, lead.as_deref(), by, owner, None, zero, complete, door.legacy, dup_target, &words, got, &seat_aliases,
        ) {
            return Ok(Decision { confirms: true, expert_confirm: Some(confirm), ..settled(None) });
        }
    }
    if prior.is_none() && !complete && !door.legacy && weighed_criteria(&reason) {
        return Err(criterion_way_on(t.root(), st, row, by));
    }
    if let Some(sha) = first_close_sha(&t.chat_dir(), &words).filter(|_| prior.is_none() && !zero) {
        if let Some(why) = super::selfclose::unfit(t.root(), row, got.get("repo").and_then(Value::as_str), &[&sha]) {
            let who = lead.as_deref().map_or(String::new(), |lead| format!(" ({lead})"));
            return Err(format!("{}: {}: {why}. Nothing was proposed. Cite the commit that did this work; if this one did it, the project's lead closes it{who}", s(row, "id"), super::selfclose::NO_COMMIT));
        }
    }
    if let Some(tail) = text::seen_tail(note) {
        if let Some(lack) = crate::resident::liveseen::seen_lack(row, tail) {
            let pre_seen = &note[..note.len() - tail.len()];
            let sha = text::cited(&words).into_iter().next();
            return Err(format!(
                "{} is not closed, missing: {lack}. {}",
                s(row, "id"),
                ready_for_note(row, pre_seen, sha.as_deref(), None),
            ));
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
    let way_out = way_out(t.root(), row, project.as_deref(), &team, &proposal);
    Ok(Decision { row, proposal: Some(proposal), way_out, lead_word: None, zero_commit: zero, confirms: false, project: project.clone(), self_close: None, expert_confirm: None, look: None })
}

#[cfg(test)]
mod restricted_merge_tests {
    // danger: lost-data: read against every parent instead of the first, a close is held by another agent's landing.
    use super::*;
    use crate::git::{Git, How};
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct Repo(PathBuf);
    impl Drop for Repo { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    /// Run `args` in `dir`, and say what it printed; a failure is the test's own failure. The identity is set here:
    /// the seat runs git under `GIT_CONFIG_GLOBAL=/dev/null`, which hides the author, so a commit answers
    /// "Author identity unknown".
    fn git(dir: &Path, args: &[&str]) -> String {
        let how = How { env: &[("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@t"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t")], ..Default::default() };
        let ran = Git { timeout: Duration::from_secs(20) }.call(dir, args, how);
        assert!(ran.ok(), "git {args:?}: {}", ran.err);
        ran.out
    }

    /// One commit of `name` in `dir`, and its sha.
    fn commit(dir: &Path, name: &str) -> String {
        std::fs::write(dir.join(name), name).unwrap();
        git(dir, &["add", "--", name]);
        git(dir, &["commit", "-q", "-m", name]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// A repo with `settings.json` naming one deletes danger path, a `main` branch with one base commit, and the lane
    /// tip `own` merged onto it; `foreign` is the trunk's own advance, standing only against the second parent.
    fn landed_repo(tag: &str, own: &str, foreign: Option<&str>) -> (Repo, String) {
        let root = std::env::temp_dir().join(format!("ddd-merge-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("repo");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(root.join("settings.json"), json!({"tasks.fab_home": root.join("fab"), "land.risky_paths": ["deletes=src/wipe.rs"]}).to_string()).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        commit(&dir, "src/base.rs");
        git(&dir, &["checkout", "-q", "-b", "lane/fix"]);
        commit(&dir, own);
        git(&dir, &["checkout", "-q", "main"]);
        if let Some(f) = foreign { commit(&dir, f); }
        git(&dir, &["merge", "-q", "--no-ff", "-m", "land lane/fix", "lane/fix"]);
        (Repo(root), git(&dir, &["rev-parse", "HEAD"]))
    }

    fn wait_reason(repo: &Repo, merge: &str) -> Option<String> {
        let row = Row::from_iter([("id".to_owned(), json!("task/25934")), ("state".to_owned(), json!("open")), ("refs".to_owned(), json!(["src/node_runner.rs"]))]);
        restricted_wait_reason(&crate::Tasks::open(&repo.0), &Settings::load(&repo.0).unwrap(), &row, None, &[merge.to_owned()], Some(&repo.0.join("repo")), &Git { timeout: Duration::from_secs(20) })
    }

    /// A merge whose second parent lacks a foreign deletes path: the first-parent diff holds only the lane's own
    /// commit, so the deletes pattern matches nothing and the close is not held (None → closes). A merge whose own
    /// diff touches the deletes path is held as a proposal (Some): a real deletion in the author's own part still is.
    #[test]
    fn a_merge_whose_second_parent_lacks_a_foreign_deletes_path_closes() {
        let (foreign, merge) = landed_repo("foreign", "src/node_runner.rs", Some("src/wipe.rs"));
        assert_eq!(wait_reason(&foreign, &merge), None, "a foreign deletes path in the second parent must not hold the close");
        let (own, merge) = landed_repo("own", "src/wipe.rs", None);
        let why = wait_reason(&own, &merge);
        assert_eq!(why.as_deref(), Some("touches `deletes` path `src/wipe.rs`"), "the author's own deletes path must hold the close: {why:?}");
    }
}

#[cfg(test)]
mod false_alarm_close_tests {
    use super::*;
    use crate::git::{Git, How};
    use crate::record::{Expect, Record};
    use fleetd_infra::duty::{Call, Duty, Refusal, Roster};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    struct Tmp(PathBuf);
    impl Drop for Tmp { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
    struct AnySeat;
    impl Roster for AnySeat {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
        fn with_authorized(&self, _: &Value, _: &str, f: &mut dyn FnMut()) -> Result<(), Refusal> { f(); Ok(()) }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let how = How { env: &[("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@t"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t")], ..Default::default() };
        let r = Git { timeout: Duration::from_secs(20) }.call(dir, args, how);
        assert!(r.ok(), "git {args:?}: {}", r.err);
        r.out
    }

    #[test]
    fn incident_false_alarm_zero_commit_refused_unless_defect_or_commit() {
        let root = std::env::temp_dir().join(format!("c18755-false-alarm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _guard = Tmp(root.clone());
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(root.join("settings.json"), json!({"tasks.fab_home": root.join("fab"), "tasks.strict_close": true}).to_string()).unwrap();
        std::fs::write(root.join("registry.json"), json!({"projects": {"fleet": {"name": "fleet", "path": repo}}}).to_string()).unwrap();
        std::fs::write(root.join("registry-authored.json"), json!({"version": 1, "projects": {"fleet": {"path": repo, "team": {"v": 1, "members": [{"seat": "lead-seat", "family": "claude", "role": "lead"}]}}}}).to_string()).unwrap();
        let chat = fleetd_chat::store::resolve_chat_store(&root, None);
        chat.ensure_dirs().unwrap();
        std::fs::write(chat.chat_dir.join("ops.jsonl"), format!("{}\n", json!({"id": "aa11bb22cc33", "ts": "2027-01-01T00:00:00Z", "from": "lead-seat", "text": "checked alarm"}))).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("src/probe.rs"), "fn ok() {}\n").unwrap();
        git(&repo, &["add", "--", "src/probe.rs"]);
        git(&repo, &["commit", "-q", "-m", "fix probe"]);
        let sha = git(&repo, &["rev-parse", "HEAD"]);
        let tasks = Tasks::open(&root);
        let seed = |id: &str, title: &str, labels: &[&str]| {
            let row = json!({"id": id, "kind": "task", "title": title, "owner": "lead-seat", "state": "open", "rev": 1,
                "created": 1_700_000_000.0, "priority": "P2", "about": "fleet", "project": "fleet",
                "refs": ["src/probe.rs"], "labels": labels, "criteria": ["probe verified"]});
            Record::open(&root, Settings::load(&root).unwrap()).unwrap().locked(|r| r.publish(row.as_object().unwrap().clone(), Expect::Absent)).unwrap();
        };
        let close = |id: &str, note: &str| -> (i64, String) {
            let req = json!({"args": [id, note]});
            let caller = json!({"name": "lead-seat", "seat_id": "lead-seat", "principal_id": "lead-seat"});
            let r = tasks.call(&Call { op: "task.close", request: req.as_object().unwrap(), caller: Some(&caller), roster: &AnySeat, deadline: Instant::now() + Duration::from_secs(30) }).unwrap();
            (r["exit"].as_i64().unwrap_or(-1), r["stderr"].as_str().unwrap_or("").to_owned())
        };
        seed("task/101", "[incident dead-lead] RED: seat-alpha silent", &["incident"]);
        seed("task/102", "incident: quota-underburn", &[]);
        seed("task/103", "Dead-lead alert fired", &["alarm"]);
        seed("task/104", "Update release docs", &["fleet"]);
        let (rc1, err1) = close("task/101", "met-by chat:aa11bb22cc33 false alarm, no action owed");
        assert!(rc1 == 2 && err1.contains("probe defect") && err1.contains("commit SHA") && err1.contains("task/<N>"), "must refuse zero-commit false alarm: rc={rc1} err={err1}");
        assert!(!err1.contains("Ready: fab task close task/101 'met-by"), "must not echo refused met-by as Ready: {err1}");
        let (rc2, err2) = close("task/101", "met-by chat:aa11bb22cc33 false alarm on task/101");
        assert_eq!(rc2, 2, "citing own task id must not bypass refusal: {err2}");
        let (rc3, err3) = close("task/102", "false positive, benign alarm");
        assert!(rc3 == 2 && err3.contains("probe defect"), "title-only incident false alarm must refuse: rc={rc3} err={err3}");
        let (rc4, err4) = close("task/101", "met-by chat:aa11bb22cc33 false alarm; probe defect filed in task/28800");
        assert_eq!(rc4, 0, "citing separate defect task must pass: {err4}");
        let (rc5, err5) = close("task/102", &format!("{sha} false alarm — fixed probe"));
        assert_eq!(rc5, 0, "commit-bearing close on incident must pass: {err5}");
        let (rc6, err6) = close("task/103", "owner-withdrawn \"false alarm, drop it\"");
        assert_eq!(rc6, 0, "confirmed owner-withdrawn on incident must pass: {err6}");
        let (rc7, err7) = close("task/104", "met-by chat:aa11bb22cc33 false alarm, no action owed");
        assert_eq!(rc7, 0, "non-incident row with false alarm must pass: {err7}");
    }
}
