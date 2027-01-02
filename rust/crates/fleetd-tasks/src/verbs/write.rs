use super::close;
use super::file::stamp;
use super::fenced::Done;
use super::hold::{bare_verdict, close_cause_refusal, hold_why, open_children, row_evidence};
use super::read::{obj, tagged_project};
use super::{
    amend_note, argv, check_readmit, closed, field, flag, json, legacy, now, owed_verdict_flags,
    repr, s, said, shlex_quote, switch, text, truthy, verdict_of, CLAIM_REF, Caller, Door, Expect,
    Map, REFS_MAX, Record, Refusal, Roster, Row, Say, Settings, TaskError, Tasks, Value,
};

#[allow(clippy::too_many_arguments)]
pub(crate) fn legacy_write(
    t: &Tasks, st: &Settings, rows: &crate::union::Rows, verb: &str, id: &str, by: &str, got: &argv::Parsed,
    fold: Option<Result<(), String>>, proof: Option<Value>, recheck_caller: Option<&Value>, roster: &dyn Roster,
    auth_refusal: &mut Option<Refusal>, decision: Option<&close::Decision<'_>>, observed_rank: &'static str,
    helper: Option<&str>, state_change: &mut Option<(Row, String, String)>, written_row: &mut Option<Row>,
    not_done: &mut bool,
) -> Result<Done, String> {
    let paths = crate::union::Paths::of(st)?;
    let (ledger, held) = legacy::home(rows, &paths, id)?;
    let mut write = legacy::Write::new(verb, id, by, got, crate::settings::QA_LABEL, fold, proof)?;
    write.observed_rank = observed_rank;
    write.checked = decision.is_some_and(|d| d.checked(&amend_note(verb, got)));
    write.helper = helper.map(str::to_owned);
    let mut committed_row: Option<Row> = None;
    let mut prev_state = String::new();
    let wrote = t.legacy_amend(st, &ledger, &held, |prev| {
        prev_state = match s(prev, "state") { "" => s(prev, "status"), st => st }.to_owned();
        check_readmit(recheck_caller, roster, auth_refusal)?;
        // A stand-down asks the task edit grant of the signed caller as well, as the native write does (fenced): never of none.
        if verb == "standdown" {
            if let Err(refusal) = recheck_caller.ok_or_else(|| Refusal::new("authentication_required"))
                .and_then(|raw| roster.authorize(raw, "events.append"))
            {
                let reason = refusal.reason.to_owned();
                *auth_refusal = Some(refusal);
                return Err(reason);
            }
        }
        if verb == "update" && !crate::update::ref_asked(got).is_empty() {
            let refs = crate::update::ref_asked(got);
            if !crate::update::may_correct(t.root(), st, prev, by)
                && !crate::update::may_add_mood_ref(t.root(), st, prev, by, &refs)
            {
                return Err(format!("only the row's owner, its project's lead or the integrator may correct {id}'s ref"));
            }
            if !legacy::open(prev) {
                return Err(format!("{id} is {}; its ref is stopped", s(prev, "status")));
            }
        }
        if verb == "standdown" {
            let maker = t.with_record(|r| Ok(r.maker(&held).map(str::to_owned))).ok().flatten();
            crate::update::may_touch_hold_with(t.root(), st, prev, by, crate::update::end_asked(got).is_some(), maker.as_deref())?;
        }
        if let Some(d) = decision {
            d.check(prev, !rows.aliases.is_empty())?;
            if let Some(proposal) = &d.proposal {
                if prev.get("close_proposal") == Some(proposal) { return Ok(None); }
                let mut next = legacy::derived(prev, now());
                next.insert("close_proposal".into(), proposal.clone());
                return Ok(Some(next));
            }
        }
        let mut next = write.change(prev, &ledger, t.root(), st)?;
        if let Some(row) = next.as_mut() {
            if !legacy::open(row) {
                close::settle(row, decision, crate::settings::QA_LABEL);
            }
            if verb == "claim" || (verb == "update" && !crate::update::clock_asked(got)) {
                crate::automeld::prepare(row, verb, by, st);
            }
            committed_row = Some(row.clone());
        }
        Ok(next)
    })?;
    let mut message = write.answer(wrote);
    if wrote {
        if let Some(committed) = committed_row.as_ref() {
            let next_state = match s(committed, "state") { "" => s(committed, "status"), st => st };
            if !prev_state.is_empty() && !next_state.is_empty() && prev_state != next_state {
                *state_change = Some((committed.clone(), prev_state, next_state.to_owned()));
            }
        }
    }
    if wrote && (verb == "claim" || (verb == "update" && !crate::update::clock_asked(got))) {
        if let Some(committed) = committed_row.as_ref() {
            let target = crate::automeld::LegacyTarget { ledger: &ledger, held: &held, rid: id };
            if let Some(notice) = crate::automeld::after_legacy(t, st, &target, committed, verb, by) {
                message.push_str("\n  ");
                message.push_str(&notice);
            }
        }
    }
    *not_done = write.not_closed;
    if write.not_closed {
        let read_back = t
            .union_rows(st)
            .ok()
            .and_then(|rows| rows.get(id).cloned())
            .map_or_else(String::new, |back| match s(&back, "state") {
                "" => s(&back, "status").to_owned(),
                st => st.to_owned(),
            });
        let state = if read_back.is_empty() { String::new() } else { format!("; the record reads back: {read_back}") };
        message.push_str(&state);
        return Ok(Done::NotDone(message));
    }
    if wrote && verb == "comment" {
        *written_row = committed_row;
    }
    Ok(if wrote { Done::Wrote(message) } else { Done::Unchanged(said(&format!("fab task {verb}"), &message)) })
}

pub(crate) fn claim(
    record: &mut Record,
    id: &str,
    by: &str,
    opts: &Map<String, Value>,
) -> Result<Done, String> {
    if opts.contains_key("reason") && !switch(opts, "force") {
        return Err("--reason goes with --force".into());
    }
    // `fenced` routes every `--force` claim to `claim_forced` (the override door) before this runs; reaching here
    // with the switch set means the route broke, and a plain claim must never answer a forced ask.
    if switch(opts, "force") {
        return Err("internal: a forced claim reached the plain claim door; the override door routes it earlier".into());
    }
    let because = field(flag(opts, "because").unwrap_or(""));
    record.locked(|r| {
        let rec = r.full(id)?.ok_or_else(|| format!("no follow-through record {id}"))?;
        if closed(&rec) {
            return Err(format!("{id} is {}; nothing to claim", s(&rec, "state")));
        }
        let refs: Vec<Value> = rec.get("refs").and_then(Value::as_array).cloned().unwrap_or_default();
        if let Some(held) = refs.iter().filter_map(Value::as_str).find(|r| r.starts_with(CLAIM_REF)) {
            let holder = &held[CLAIM_REF.len()..];
            if holder.to_lowercase() == by.to_lowercase() {
                crate::fromoutside::hand_to(r.root(), &rec, by);
                return Ok(Done::Unchanged(said("fab task claim", &format!("claimed by you ({held})"))));
            }
            return Err(format!("{id} is claimed by {holder} ({held}); a second taker is refused (--force --reason TEXT takes it)"));
        }
        if refs.len() >= REFS_MAX {
            return Err(format!("{id} carries {} refs, the most a record holds", refs.len()));
        }
        let mut row = rec.clone();
        let mut refs = refs;
        refs.push(Value::from(format!("{CLAIM_REF}{}", field(by))));
        row.insert("refs".into(), Value::Array(refs));
        if crate::record::owner_of(&rec).is_empty() {
            row.insert("owner".into(), Value::from(field(by)));
        }
        row.insert("rev".into(), Value::from(rec.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1));
        let note = if because.is_empty() { format!("claimed by {by}") } else { because.clone() };
        crate::resident::after::begin(&mut row, now());
        crate::fromoutside::taken_up(&mut row, r.root(), by, None);
        if crate::fromoutside::asker(r.root(), by, None).is_none() { crate::fromoutside::unstamp(&mut row, r); }
        stamp(&mut row, "claim", by, Value::from(note), now());
        crate::automeld::prepare(&mut row, "claim", by, &r.settings);
        let published = r.publish(row, Expect::Row(&rec))?;
        crate::fromoutside::hand_to(r.root(), &published, by);
        Ok(Done::Wrote(format!("{id} is yours (claimed:{})", field(by))))
    })
}

/// Called under the custody lock. The record lock refreshes the witness after waiting for any writer.
fn force_witness(t: &Tasks, id: &str) -> Result<Value, String> {
    t.with_record(|record| record.locked(|r| Ok(r.full(id)?.map(Value::Object).unwrap_or(Value::Null))))
}

pub(crate) fn may_force(t: &Tasks, st: &Settings, rec: &Row, force: &crate::override_door::Force) -> Result<Option<String>, String> {
    let project = tagged_project(rec);
    let lead = project.and_then(|p| t.project_lead(p).ok());
    crate::override_door::authorize(force, project, &st.override_force_by, lead.as_deref(), &crate::owner::owner_names(st), false)?;
    Ok(lead)
}

/// An earlier force intent on this row, settled one way or the other before another may start.
pub(crate) fn recover_prepared(t: &Tasks, id: &str, rid: &str) -> Result<Result<(), String>, String> {
    let recovered = t.with_custody(|c| c.actuator().recover_force(rid, || force_witness(t, id)))?;
    if matches!(recovered["state"].as_str(), Some("committed" | "undone")) {
        return Ok(Ok(()));
    }
    Ok(Err(format!("UNKNOWN: earlier force intent unresolved: {}", recovered["why"].as_str().unwrap_or(""))))
}

/// One forced move of a row past `old`: `kind` is `claim` (the exclusive mark) or `owner` (`fleet step --owner`).
pub(crate) struct Forced<'a> {
    pub(crate) id: &'a str,
    pub(crate) by: &'a str,
    pub(crate) to: &'a str,
    pub(crate) old: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) force: &'a crate::override_door::Force,
    pub(crate) lead: Option<&'a str>,
    pub(crate) lease: Option<&'a str>,
    pub(crate) approve: bool,
}

/// A proposal and the command that commits it, or a move made and the command that puts the row back.
pub(crate) enum Moved {
    Proposed(String),
    Done { undo: String },
}

pub(crate) fn force_move(t: &Tasks, ask: &Forced<'_>, rec: &Row, source: &std::path::Path, planned: Row) -> Result<Result<Moved, String>, String> {
    let (id, to, old) = (ask.id, ask.to, ask.old);
    let undo = format!("fab task handoff {id} {old} --because 'undo forced move'");
    let native = crate::actuator::NativeIntent {
        source: source.to_string_lossy().into_owned(),
        before: Value::Object(rec.clone()),
        after: Value::Object(planned),
    };
    let forced = t.with_custody(|c| {
        // Keep the ledger locked until force returns: a record-only writer either precedes our fresh read
        // or observes the durable receipt in Record::publish. Nothing reacquires the fold while we hold it.
        let mut held = None;
        c.actuator().force(
            id,
            to,
            ask.force,
            Some(old),
            ask.lead,
            ask.kind,
            undo,
            Some(native),
            || t.with_record_write("claim", |r| {
                held = Some(r.writer_guard()?);
                r.refresh()?;
                Ok(r.full(id)?.map(Value::Object).unwrap_or(Value::Null))
            }),
            ask.lease,
            ask.approve,
            None,
            Some(ask.by),
        )
    })?;
    match forced["state"].as_str() {
        Some("proposed") => return Ok(Ok(Moved::Proposed(forced["apply"].as_str().unwrap_or("").to_owned()))),
        Some("acted") => {}
        state => {
            return Ok(Err(format!(
                "the forced move was not recorded ({}: {}); nothing was written",
                state.unwrap_or("?"),
                forced["why"].as_str().unwrap_or("")
            )));
        }
    }
    let rid = forced["receipt_id"].as_str().unwrap_or("");
    let settled = t.with_custody(|c| {
        c.actuator().publish_and_settle_force(rid, id, to, |planned| {
            t.with_record_write("claim", |record| record.locked(|r| r.publish(planned, Expect::Row(rec)).map(Value::Object)))
        })
    })?;
    if settled["state"] == "committed" {
        let _ = t.with_custody(|c| c.actuator().deliver(rid));
    } else {
        // A failed append can have landed. Recovery reads under custody and delivers only on proof of commit.
        let recovered = t.with_custody(|c| c.actuator().recover_force(rid, || force_witness(t, id)))?;
        if recovered["state"] != "committed" {
            let mut err = settled["why"].as_str().unwrap_or("forced move not committed").to_owned();
            if recovered["state"] != "undone" {
                err = format!("{err}; force recovery UNKNOWN: {}", recovered["why"].as_str().unwrap_or(""));
            }
            return Ok(Err(err));
        }
    }
    Ok(Ok(Moved::Done { undo: forced["override"]["undo"].as_str().unwrap_or("").to_owned() }))
}

pub(crate) fn claim_forced(t: &Tasks, mut say: Say, id: &str, by: &str, got: &argv::Parsed) -> Result<Say, TaskError> {
    let st = Settings::load(t.root())?;
    let force = match crate::override_door::ask(by, flag(&got.opts, "reason"), "cli") {
        Ok(f) => f,
        Err(why) => return Ok(say.fail(2, &format!("fab task claim: {why}"))),
    };
    // Read failure is distinct from no pending receipt. Recovery can restore a lease, so read that afterwards.
    let prepared = match t.with_custody(|c| c.actuator().prepared_force(id)) {
        Ok(Ok(pending)) => pending,
        Ok(Err(why)) => return Ok(say.fail(2, &format!("fab task claim: UNKNOWN: {why}"))),
        Err(e) if e.contains("not bound") => {
            return Ok(say.fail(2, "fab task claim: UNKNOWN: no custody owner is bound to fence the old holder, so nothing was forced (two writers on one row is the failure a forced move must not make)"));
        }
        Err(e) => return Err(e.into()),
    };
    let (rec, source) = t.with_record_write("claim", |r| {
        r.refresh()?;
        Ok((r.full(id)?, r.path().to_path_buf()))
    })?;
    let Some(rec) = rec else {
        return Ok(say.fail(2, &format!("fab task claim: no follow-through record {id}")));
    };
    if closed(&rec) {
        return Ok(say.fail(2, &format!("fab task claim: {id} is {}; nothing to claim", s(&rec, "state"))));
    }
    let refs: Vec<Value> = rec.get("refs").and_then(Value::as_array).cloned().unwrap_or_default();
    let holder = refs.iter().filter_map(Value::as_str).find_map(|r| r.strip_prefix(CLAIM_REF));
    let already_held = holder.is_some_and(|h| h.to_lowercase() == by.to_lowercase());
    if already_held && prepared.is_none() {
        say.out(&said("fab task claim", &format!("claimed by you ({CLAIM_REF}{})", holder.unwrap_or_default())));
        return Ok(say);
    }
    let lead = match may_force(t, &st, &rec, &force) {
        Ok(lead) => lead,
        Err(why) => return Ok(say.fail(2, &format!("fab task claim: {why}"))),
    };
    if let Some(rid) = prepared {
        if let Err(why) = recover_prepared(t, id, &rid)? {
            return Ok(say.fail(2, &format!("fab task claim: {why}")));
        }
    }
    if already_held {
        say.out(&said("fab task claim", &format!("claimed by you ({CLAIM_REF}{})", holder.unwrap_or_default())));
        return Ok(say);
    }
    let lease = match t.with_custody(|c| c.actuator().lease_of(id))? {
        Ok(holder) => holder,
        Err(why) => return Ok(say.fail(2, &format!("fab task claim: UNKNOWN: {why}"))),
    };
    let old = holder.or_else(|| lease.as_deref().filter(|l| l.to_lowercase() != by.to_lowercase()));
    let Some(old) = old else {
        return Ok(say.fail(2, &format!("fab task claim: {id} has no other claimant to force it from; claim it without --force")));
    };
    let because = field(flag(&got.opts, "because").unwrap_or(""));
    let to = field(by);
    let mut planned_refs: Vec<Value> = refs
        .iter()
        .filter(|r| !r.as_str().is_some_and(|r| r.starts_with(CLAIM_REF)))
        .cloned()
        .collect();
    planned_refs.push(Value::from(format!("{CLAIM_REF}{to}")));
    let mut planned = rec.clone();
    planned.insert("refs".into(), Value::Array(planned_refs));
    planned.insert(
        "rev".into(),
        Value::from(rec.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1),
    );
    let note = format!(
        "{}; forced by {}: {}",
        if because.is_empty() { format!("claimed by {by}") } else { because },
        force.by,
        force.reason
    );
    crate::fromoutside::taken_up(&mut planned, t.root(), by, None);
    stamp(&mut planned, "claim", by, Value::from(note), now());
    crate::automeld::prepare(&mut planned, "claim", by, &st);
    let ask = Forced { id, by, to: &to, old, kind: "claim", force: &force, lead: lead.as_deref(), lease: lease.as_deref(), approve: switch(&got.opts, "apply") };
    let handed = planned.clone();
    match force_move(t, &ask, &rec, &source, planned)? {
        Ok(Moved::Proposed(apply)) => say.out(&format!("forced move of {id}: proposed, nothing was written; apply it with: {apply}")),
        Ok(Moved::Done { undo }) => {
            crate::fromoutside::hand_to(t.root(), &handed, by);
            let _ = crate::automeld::after_native(t, &st, id, "claim", by);
            say.out(&format!("{id} is yours (claimed:{to}), forced from {old}; {old} is fenced off it and told. Undo: {undo}"));
        }
        Err(why) => return Ok(say.fail(2, &format!("fab task claim: {why}"))),
    }
    Ok(say)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn amend(
    record: &mut Record, verb: &str, id: &str, by: &str, got: &argv::Parsed, caller: &Caller,
    recheck_caller: Option<&Value>, roster: &dyn Roster, auth_refusal: &mut Option<Refusal>,
    fold: Option<Result<(), String>>, proof: Option<Value>, decision: Option<&close::Decision<'_>>,
    observed_rank: &'static str, closed_rank: &'static str, door: Door, helper: Option<&str>,
    look_check: Option<&crate::close_proposal::LookCheck>,
    file_look: Option<Option<Vec<String>>>,
    close_is_change: bool,
    self_close_offer: Option<String>,
    state_change: &mut Option<(Row, String, String)>,
    written_row: &mut Option<Row>,
) -> Result<Done, String> {
    let note = amend_note(verb, got);
    let closing = verb == "close" || switch(&got.opts, "close");
    let stay_asked = switch(&got.opts, "open_children_stay");
    record.locked(|r| {
        check_readmit(recheck_caller, roster, auth_refusal)?;
        let current = r.full(id)?.ok_or_else(|| format!("no task {id} in the native record or the routed task union"))?;
        if s(&current, "kind") != "task" {
            return Err(format!("{id} moved while it was read; run it again"));
        }
        if let Some(scope) = current.get("scope").filter(|v| !v.is_null()) {
            if scope.as_str() != caller.project_id {
                return Err("task belongs to a different native identity scope".into());
            }
        }
        if note.trim().is_empty() {
            let what = if verb == "observed" { "evidence" } else { "text" };
            if verb == "close" {
                let extra = close_cause_refusal(flag(&got.opts, "cause")).filter(|_| door == Door::Cli)
                    .map_or(String::new(), |why| format!(" Also: {why}."));
                let ready = close::ready_for_note(&current, "", None, close::refusal_tail(&got.opts, false).as_deref());
                return Err(format!("a {verb} needs nonempty {what}.{extra} {ready}"));
            }
            return Err(format!("a {verb} needs nonempty {what}"));
        }
        if let Some(d) = decision { d.check(&current, false)?; }
        let now = now();
        let mut row = current.clone();
        let asker = crate::fromoutside::asker(r.root(), by, helper);
        let cause = flag(&got.opts, "cause");
        if cause.is_some() && !closing {
            return Err("--cause is read only on a close (close, or observed --close)".to_owned());
        }
        if let Some(c_why) = close_cause_refusal(cause).filter(|_| closing && door == Door::Cli) {
            let cited = text::cited(&close::own_words(&row, &note));
            let mut why = format!("{c_why}.");
            let repair = if verb == "close" { close::refusal_note(&row, &note, &mut why) } else { note.as_str() };
            let tail = (verb == "close").then(|| close::refusal_tail(&got.opts, false)).flatten();
            let ready = close::ready_for_note(&row, repair, cited.first().map(String::as_str), tail.as_deref());
            return Err(format!("{why} {ready}"));
        }
        let message;
        let (mut due_said, mut criteria_answer) = ("", String::new());
        let mut reopened_by_look = false;
        let mut held_close = false;
        if let Some(proposal) = decision.and_then(|d| d.proposal.as_ref()) {
            if row.get("criteria_goal").is_some_and(truthy) {
                return Err("criteria goals do not take task close proposals".into());
            }
            if row.get("close_proposal") == Some(proposal) {
                return Ok(Done::Unchanged(format!("unchanged proposal on {id}")));
            }
            row.insert("close_proposal".into(), proposal.clone());
            if let Some((repo, sha)) = close::live_wait(r.root(), &row, proposal, &fleetd_chat::store::resolve_chat_store(r.root(), None).chat_dir, r.settings.git_timeout) {
                let item = format!("live:{sha}");
                let mut after = crate::resident::after::items_of(&row);
                if !after.contains(&item.as_str()) {
                    after.push(item.as_str());
                    row.insert("after".into(), Value::from(after));
                    row.insert("after_repo".into(), Value::from(repo));
                    for key in ["after_freed", "after_begun"] {
                        row.remove(key);
                    }
                }
            }
            message = format!("proposed close on {id}{}", close::criteria_said(&row, by, &note).1);
        } else if verb == "comment" {
            let mut comments: Vec<Value> = row.get("comments").and_then(Value::as_array).cloned().unwrap_or_default();
            let text = crate::fromoutside::remark(&note, asker.as_ref());
            if let Some(at) = comments.iter().rposition(|c| c.get("by").and_then(Value::as_str) == Some(by) && c.get("text").and_then(Value::as_str) == Some(text.as_str())) {
                return Ok(Done::Unchanged(said("fab task comment", &format!("unchanged {id} (comment {} carries this text)", at + 1))));
            }
            let mut entry = json!({"by": by, "text": text, "at": now});
            if let Some(h) = helper {
                entry.as_object_mut().unwrap().insert("helper".into(), Value::String(h.to_owned()));
            }
            comments.push(entry);
            row.insert("comments".into(), Value::Array(comments));
            if close_is_change {
                row.insert(crate::resident::liveseen::CLOSE_IS_THE_CHANGE.into(), Value::Bool(true));
            }
            match file_look {
                Some(Some(names)) => {
                    row.insert(crate::resident::liveseen::FILE_LOOK.into(), Value::from(names));
                }
                Some(None) => {
                    row.remove(crate::resident::liveseen::FILE_LOOK);
                }
                None => {}
            }
            // What a `BLOCKED: waits for ...` waits for, judged before the lock.
            let waits = crate::update::after_asked(got);
            if !waits.is_empty() {
                row.insert("after".into(), Value::from(waits));
                for key in ["after_freed", "after_begun", "after_repo"] { row.remove(key); }
                if let Some(repo) = flag(&got.opts, "after_repo") { row.insert("after_repo".into(), Value::from(repo)); }
            }
            if let Some(check) = look_check {
                match crate::close_proposal::apply_look_comment(&mut row, by, &note, now, check) {
                    crate::close_proposal::LookOutcome::Reopened { closer, reason } => {
                        reopened_by_look = true;
                        message = format!("reopened {id} (wrong end by {closer}): {reason} (set as next)");
                    }
                    crate::close_proposal::LookOutcome::Looked => {
                        message = format!("commented on {id} (look ended; look recorded by {by}; ended, look owed cleared)");
                    }
                    crate::close_proposal::LookOutcome::Waits { event } => {
                        message = format!("commented on {id} (look still owed; no wrong end counted; the look waits for: {event})");
                    }
                    crate::close_proposal::LookOutcome::EventCame => {
                        message = format!("commented on {id} (look still owed; event recorded by {by}; ready for look)");
                    }
                    crate::close_proposal::LookOutcome::Note => {
                        message = format!("commented on {id} (look still owed; kept as a note; to open the row again: NOT SEEN: WHAT YOU SAW)");
                    }
                    crate::close_proposal::LookOutcome::StillOwed { why } => {
                        message = format!("commented on {id} (look still owed: {why})");
                    }
                    crate::close_proposal::LookOutcome::None => {
                        if let Some(why) = crate::resident::liveseen::seen_lack(&row, &note) {
                            if crate::close_proposal::provisional_look_owed(&row) {
                                message = format!("stored, look still owed (does not count yet: {why})\n  fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'");
                            } else {
                                message = format!("stored, but it does not count yet: {why}\n  fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'");
                            }
                        } else {
                            message = format!("commented on {id}");
                        }
                    }
                }
            } else if let Some(why) = crate::resident::liveseen::seen_lack(&row, &note) {
                message = format!("stored, but it does not count yet: {why}\n  fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'");
            } else {
                message = match self_close_offer {
                    Some(offer) => format!("commented on {id}\n{offer}"),
                    None => format!("commented on {id}"),
                };
            }
        } else {
            let observed = obj(&row, "observed");
            if closed(&row) {
                let same_observation = observed.is_some_and(|o| s(o, "by") == by && s(o, "evidence") == note);
                if s(&row, "state") == "done" && (verb == "close" || same_observation) {
                    return Ok(Done::Unchanged(said(&format!("fab task {verb}"), &format!("unchanged {id}"))));
                }
                let way = if crate::close_proposal::can_apply_look_comment(&row) {
                    format!(". Your look is a comment: fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'")
                } else {
                    String::new()
                };
                return Err(format!("task is already {}; nothing was recorded{way}", s(&row, "state")));
            }
            let land = obj(&row, "landed").cloned().unwrap_or_default();
            if verb == "observed" && !closing {
                if let Some(o) = observed {
                    if s(o, "by") == by && s(o, "evidence") == note && o.get("sha") == land.get("sha").or(Some(&Value::Null)) {
                        return Ok(Done::Unchanged(said("fab task observed", &format!("unchanged {id}"))));
                    }
                }
            }
            if verb == "close" && bare_verdict(&note, &row) {
                return Err(format!("{} says only that the work is finished, and a close must say what was observed: name the path, the command, the count, the row or job id, or the quoted output that settles it (task/1117)", repr(&note)));
            }
            if row.get("criteria_goal").is_some_and(truthy) {
                return Err("criteria goals close only through fab goal report or owner-authorized supersede".into());
            }
            let qa = crate::settings::QA_LABEL.to_owned();
            let asked = obj(&row, "qa_close").cloned().unwrap_or_default();
            let stay = if closing { stay_asked } else { asked.get("open_children_stay") == Some(&Value::Bool(true)) };
            let children = if closing { open_children(r, id) } else { Vec::new() };
            if !children.is_empty() && !stay {
                return Err(format!("open sub-tasks: {}; close them first or explicitly use --open-children-stay", children.join(", ")));
            }
            let held = if verb == "close" && !qa.is_empty() { hold_why(&row, &note, fold.as_ref(), proof.is_some() || decision.is_some_and(|d| d.checked(&note))) } else { None };
            let mut labels: Vec<Value> = row.get("labels").and_then(Value::as_array).cloned().unwrap_or_default();
            let has_qa = labels.iter().any(|l| l.as_str() == Some(qa.as_str()));
            if let Some(why) = held {
                held_close = true;
                if has_qa && s(&asked, "reason") == note && (asked.get("open_children_stay") == Some(&Value::Bool(true))) == stay {
                    let read_back = s(&row, "state");
                    return Ok(Done::NotDoneUnchanged(said("fab task close", &format!("unchanged {id}; {qa}; the record reads back: {read_back}"))));
                }
                if !has_qa {
                    labels.push(Value::from(qa.as_str()));
                }
                row.insert("labels".into(), Value::Array(labels));
                row.insert("qa_close".into(), json!({"reason": note, "why": why, "ts": now, "by": by, "open_children_stay": stay}));
                message = format!("{id} is {qa}, not closed: {why}; record a check with fab task observed {id} --evidence {} --close{}", shlex_quote(&note), owed_verdict_flags(&row));
            } else {
                if verb == "observed" {
                    let mut observed = json!({"evidence": note, "by": by, "ts": now, "owner": land.get("owner"),
                        "land": land.get("land"), "sha": land.get("sha"), "rank": observed_rank});
                    if let Some(proof) = &proof {
                        observed["commit"] = proof.clone();
                    }
                    if door == Door::Machine {
                        if let Some(act) = crate::record::answer_stamp(&current) {
                            observed["prior_act"] = json!({"by": act.get("by"), "at": act.get("at")});
                        }
                    }
                    row.insert("observed".into(), observed);
                    if close::reverted(observed_rank, &note) {
                        row.remove("close_proposal");
                    }
                    if row.contains_key("labels") {
                        labels.retain(|l| qa.is_empty() || l.as_str() != Some(qa.as_str()));
                        row.insert("labels".into(), Value::Array(labels));
                    }
                    row.remove("qa_close");
                }
                if closing {
                    row.insert("state".into(), Value::from("done"));
                    let mut shut = json!({"why": note, "by": by, "at": now, "rank": closed_rank});
                    if let Some(proof) = decision.and_then(|d| d.self_close.as_ref()) {
                        shut["self_close"] = proof.clone();
                    }
                    if let Some(confirm) = decision.and_then(|d| d.expert_confirm.as_ref()) {
                        shut["expert_confirm"] = confirm.clone();
                    }
                    if let Some(look) = decision.and_then(|d| d.look.as_ref()) {
                        shut["look"] = look.clone();
                    }
                    let (criteria, criteria_said) = close::criteria_said(&row, by, &note);
                    if !criteria.is_empty() {
                        shut["criteria"] = json!(criteria);
                    }
                    row.insert("closed".into(), shut);
                    if let Some((learned, ended)) = verdict_of(&got.opts) {
                        row.insert("verdict".into(), json!({"learned": learned, "ended": ended, "by": by, "at": now}));
                    }
                    if row.get("scale_task").is_none() && crate::verdict_due::closes_scale(&row) {
                        if let Some(child) = crate::verdict_due::open_scale_task(r, id, &row, by, now)? {
                            row.insert("scale_task".into(), Value::from(child));
                        }
                    }
                    if let Some(truth) = crate::duetruth::of(&row, now, cause) {
                        row.insert("due_truth".into(), truth);
                    }
                    let late = crate::duetruth::is_late(&row, now);
                    if late && cause.is_none() {
                        due_said = " (late, no cause named)";
                    } else if !late && cause.is_some() {
                        due_said = " (--cause is kept only on a late close; this close is not late)";
                    }
                    criteria_answer = criteria_said;
                    if verb == "close" {
                        if let Some(proof) = &proof {
                            row.insert("closed_commit".into(), proof.clone());
                        }
                    }
                    if verb == "close" && !text::specific(&note) && !row_evidence(&row) {
                        row.insert("closed_unverified".into(), json!({"why": "closed on a described outcome with no checkable token", "by": by, "ts": now}));
                    } else {
                        row.remove("closed_unverified");
                    }
                    close::settle(&mut row, decision, &qa);
                    match close::dropped_by_shape(&row, &note) {
                        Some(why) => { row.insert("dropped_because".into(), Value::from(why)); }
                        None => { row.remove("dropped_because"); }
                    }
                    if !children.is_empty() {
                        row.insert("open_children_at_close".into(), json!(children));
                    }
                }
                // A close on the project lead's word over a row that names no path of its own: a machine proof of an unpathed row
                // does not exist, so the answer says what that is worth and the row keeps the one line beside the close it just
                // made. No new refusal, and a scoped row proves and says nothing.
                let on_word = closing
                    && proof.is_some()
                    && decision.is_some_and(|d| d.lead_word.is_some())
                    && !crate::commitproof::has_close_scope(r.root(), &r.settings, &current, None, flag(&got.opts, "repo"));
                if on_word {
                    row.insert("closed_on_word".into(), json!(crate::commitproof::ON_YOUR_WORD));
                }
                let mut said = if on_word { format!(" ({})", crate::commitproof::ON_YOUR_WORD) } else { String::new() };
                if closing {
                    if let Some(look) = decision.and_then(|d| d.look.as_ref()) {
                        if look.get("state").and_then(Value::as_str) == Some(crate::close_proposal::ENDED_LOOK_OWED) {
                            if let Some(ev) = look.get("look_event").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                said.push_str(&format!(" ({}; waits for: {ev})", crate::close_proposal::ENDED_LOOK_OWED));
                            } else {
                                said.push_str(&format!(" ({})", crate::close_proposal::ENDED_LOOK_OWED));
                            }
                        }
                    }
                }
                message = format!("{}{id}{said}{due_said}{criteria_answer}", match (closing, verb) {
                    (true, "observed") => "observed and closed ",
                    (true, _) => "closed ",
                    _ => "observed ",
                });
            }
        }
        let event = if decision.is_some_and(|d| d.proposal.is_some()) {
            "close_proposal"
        } else if reopened_by_look {
            "reopen"
        } else {
            verb
        };
        match &asker {
            Some(asker) => crate::fromoutside::wrote(&mut row, &current, asker),
            None => crate::fromoutside::unstamp(&mut row, r),
        }
        stamp(&mut row, event, by, Value::from(note.as_str()), now);
        row.insert("rev".into(), Value::from(current.get("rev").and_then(Value::as_u64).unwrap_or(0) + 1));
        row.insert("touched".into(), Value::from(now));
        if event == "reopen" {
            row.insert("reopen_at".into(), Value::from(now));
        }
        let old_state = s(&current, "state").to_owned();
        let new_state = s(&row, "state").to_owned();
        let changed = (old_state != new_state).then(|| row.clone());
        let published = r.publish(row, Expect::Row(&current))?;
        if let Some(changed_row) = changed {
            *state_change = Some((changed_row, old_state, new_state));
        }
        if !closing && is_use_event(event) {
            crate::verdict_due::stamp_verdict_due(r, id, by, now)?;
        }
        if held_close {
            let read_back = match s(&published, "state") {
                "" => s(&published, "status").to_owned(),
                st => st.to_owned(),
            };
            return Ok(Done::NotDone(format!("{message}; the record reads back: {read_back}")));
        }
        if verb == "comment" {
            *written_row = Some(published);
        }
        Ok(Done::Wrote(message))
    })
}

/// Whether a ledger event kind reads as one distinct successful use of a work artifact (the same set
/// `verdict_due::USE_KINDS` counts): observed, claim, handoff, update, place. Lifecycle writes (add,
/// comment) and the close itself are not uses, so they never make a verdict due.
fn is_use_event(ev: &str) -> bool {
    crate::verdict_due::is_use(ev)
}
