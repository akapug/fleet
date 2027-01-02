use super::close;
use super::hold::{close_cause_refusal, fold_verdict};
use super::read::tagged_project;
use super::selfclose;
use super::write::{amend, claim, claim_forced, legacy_write};
use super::{
    after, amend_note, argv, blockend, close_after_call, close_call, closed, flag, goal_id,
    resolve_task_id, s, step_call, shlex_quote, switch, text, verdict_of, Asker, Caller, Door,
    Home, legacy, Opt, Refusal, Roster, Row, Say, Settings, TaskError, Tasks, Today, Value,
};
use crate::argv::COMMENT_FORM;

// ---- fenced writes --------------------------------------------------------------------------------------------

/// What a fenced write answers: a written message, an unchanged one (the said form), a third answer for an act that did not happen (exit 3), or a refusal (exit 2).
#[allow(clippy::enum_variant_names)]
pub(crate) enum Done {
    Wrote(String),
    Unchanged(String),
    /// The act did not happen, yet the row CARRIES what was written on it (a held close's labels and qa_close): exit 3,
    /// the state read back from the record named in the text. `wrote` is true, so the row's custody revision moves
    /// (crate::custody `task_write`): a reading taken before this write may not act on the row it changed.
    NotDone(String),
    /// The act did not happen and the record holds nothing new (a repeat of a close already held, whose `qa_close`
    /// already carries this exact reason): exit 3 with the state read back, and `wrote` is false, so no custody
    /// revision moves. Only this one is untouched: every other `NotDone` wrote its hold onto the row.
    NotDoneUnchanged(String),
}

pub(crate) fn fenced_opts(verb: &str) -> (&'static [Opt], bool) {
    match verb {
        "update" => (&crate::update::OPTS, false),
        "standdown" => (&[Opt("--until", "until", true, false), Opt("--end", "end", true, false), Opt("--ends", "ends", true, false)], true),
        "claim" => (&[Opt("--because", "because", true, false), Opt("--force", "force", false, false),
            Opt("--reason", "reason", true, false), Opt("--apply", "apply", false, false)], false),
        "comment" => (&[Opt("--stdin", "stdin", false, false), Opt("--project", "project", true, false)], true),
        "close" => (&[Opt("--open-children-stay", "open_children_stay", false, false), Opt("--repo", "repo", true, false),
            Opt("--because", "because", true, false),
            Opt("--cause", "cause", true, false),
            Opt("--learned", "learned", true, false), Opt("--ended", "ended", true, false)], true),
        "observed" => (&[Opt("--evidence", "evidence", true, true), Opt("--close", "close", false, false),
            Opt("--open-children-stay", "open_children_stay", false, false), Opt("--repo", "repo", true, false),
            Opt("--cause", "cause", true, false),
            Opt("--learned", "learned", true, false), Opt("--ended", "ended", true, false)], false),
        _ => (&[Opt("--evidence", "evidence", true, true), Opt("--close", "close", false, false),
            Opt("--open-children-stay", "open_children_stay", false, false), Opt("--repo", "repo", true, false),
            Opt("--cause", "cause", true, false)], false),
    }
}

/// `comment` takes `--repo PATH` and leaves it unused, since `close` takes it and a comment looks up no sha. Only ahead
/// of the first word of the text, so a `--repo` somebody writes about is never taken out of what they say.
fn without_comment_repo<'a>(verb: &str, args: &'a [String]) -> std::borrow::Cow<'a, [String]> {
    let mut i = 0;
    let mut ids = 0;
    while verb == "comment" && i < args.len() {
        match args[i].as_str() {
            "--repo" if i + 1 < args.len() => {
                let mut kept = args.to_vec();
                kept.drain(i..i + 2);
                return kept.into();
            }
            "--project" => i += 2,
            "--stdin" => i += 1,
            word if !word.starts_with('-') && ids == 0 => {
                ids += 1;
                i += 1;
            }
            _ => break,
        }
    }
    args.into()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fenced(t: &Tasks, mut say: Say, verb: &str, args: &[String], caller: &Caller, raw_caller: Option<&Value>, roster: &dyn Roster, cwd: Option<&str>, door: Door, helper: Option<&str>) -> Result<Say, TaskError> {
    let (opts, text) = fenced_opts(verb);
    let ends_alone = verb == "standdown" && args.iter().any(|a| a == "--ends" || a.starts_with("--ends="));
    let end_only = verb == "standdown" && args.iter().any(|a| a == "--end" || a.starts_with("--end="));
    let text = text && !end_only;
    let optional_text = ends_alone;
    let settings = Settings::load(t.root())?;
    let appends: &[&str] = if verb == "update" { &crate::update::UPDATE_APPENDS } else { &[] };
    let args = &*without_comment_repo(verb, args);
    let mut got = match argv::parse_with_appends_opt(args, opts, text, optional_text, appends, &|dest, value| {
        (verb == "update").then(|| crate::update::refused_choice(dest, value)).flatten()
    }) {
        Ok(got) => got,
        Err(e) if verb == "comment" && (e == "the following arguments are required: text" || e.starts_with("unrecognized arguments:")) => {
            return Ok(say.fail(2, &format!("fab task comment: {e}: {COMMENT_FORM}, or pipe them in with --stdin")));
        }
        Err(e) if verb == "observed" && (e.contains("--evidence") || e.starts_with("unrecognized arguments:")) => {
            return Ok(say.fail(2, &format!("fab task observed: {e}: what you saw goes in one quoted word after --evidence: fab task observed task/N --evidence \"WHAT YOU SAW\"")));
        }
        Err(e) if verb == "close" && e == "the following arguments are required: text" => {
            let id = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "ID".to_owned());
            return Ok(say.fail(2, &format!(
                "fab task close: {e}: text is the SEEN sentence, without a flag: {}\nnote: nothing was changed in code: \
                 fab task close {id} 'measured chat:ROW job_id_or_file', where the chat row names that file and the \
                 file holds what was seen",
                close_call(t, args),
            )));
        }
        Err(e) if verb == "update" && e.starts_with("unrecognized arguments") && args.iter().any(|a| a == "--act" || a == "--next") => {
            return Ok(say.fail(2, &format!("fab task update: {e}; the call that takes it, filled from what you typed: `{}`", step_call(args))));
        }
        Err(e) if verb == "close" && e.starts_with("unrecognized arguments") && args.iter().any(|a| a == "--after") => {
            return Ok(say.fail(2, &format!("fab task close: {e}; the call that takes it, filled from what you typed: `{}`", close_after_call(args))));
        }
        Err(e) if verb == "update" && e.starts_with("unrecognized arguments") && args.iter().any(|a| a == "--abandon") => {
            let id = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "task/N".to_owned());
            return Ok(say.fail(
                2,
                &format!("fab task update: --abandon is not an update ask; to end the row as no longer needed run `fleet step {id} --abandon WHY`"),
            ));
        }
        Err(e) if verb == "update" && e.starts_with("unrecognized arguments") && args.iter().any(|a| a == "--owner" || a.starts_with("--owner=")) => {
            let id = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "task/N".to_owned());
            return Ok(say.fail(2, &format!("fab task update: --owner is not an update ask; to hand the row over run `fab task handoff {id} SEAT`")));
        }
        Err(e) if verb == "close" && e.starts_with("unrecognized arguments") => {
            return Ok(say.fail(2, &format!("fab task close: {e}; the whole call that works, filled from what you typed: {}", close_call(t, args))));
        }
        Err(e) if verb == "close" && e.contains("arguments are required") && e.contains("text") => {
            return Ok(say.fail(2, &format!("fab task close: {e}; text is the SEEN sentence, without a flag; the whole call that works, filled from what you typed: {}", close_call(t, args))));
        }
        Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}"))),
    };
    if verb == "update" {
        if let Err(e) = crate::update::checked(&mut got, &settings) {
            return Ok(say.fail(2, &format!("fab task {verb}: {e}")));
        }
    }
    say.gate = close::Gate::Validation;
    let id = got.id.clone().unwrap_or_default();
    if goal_id(&id) {
        return Ok(say.fail(
            2,
            &format!("fab task {verb}: use a full canonical task id, not a goal id: {id} is a goal, and {verb} writes a \
                      task/N row (fab task list shows them; fab task show {id} reads the goal)"),
        ));
    }
    let state = t.state_root();
    let asker = Asker { root: t.root(), state: &state, seat: caller.name, cwd };
    let id = match t.with_record_write(verb, |r| {
        r.refresh()?;
        Ok(resolve_task_id(&id, r, &asker))
    }) {
        Ok(Ok(rid)) => rid,
        Ok(Err(why)) => return Ok(say.fail(2, &format!("fab task {verb}: {why}"))),
        Err(why) => return Err(TaskError::Unavailable(why)),
    };
    let Some(by) = caller.name else {
        return Ok(say.fail(2, &format!("fab task {verb}: author UNKNOWN — no seat key was proved on this call. Nothing was written")));
    };
    if let Some(project) = flag(&got.opts, "project").filter(|_| verb == "update").map(str::to_owned) {
        match crate::update::moved_project(t.root(), &project) {
            Ok(project) => got.opts.insert("project".into(), Value::from(project)),
            Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}"))),
        };
    }
    let st = Settings::load(t.root())?;
    if verb == "update" && crate::update::after_asked(&got).iter().any(|w| *w != "none") {
        let union = match t.union_rows(&st) {
            Ok(rows) => rows,
            Err(why) => return Ok(say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}"))),
        };
        let words = crate::update::after_asked(&got);
        let judged = t.with_record_write(verb, |r| {
            r.refresh()?;
            let row_of = |rid: &str| after::row_in(r, Some(&union), rid);
            Ok(after::asked(Some(&id), &words, &row_of, &|sha| after::full_sha(cwd, sha), t.root(), cwd))
        })?;
        match judged {
            Ok((items, repo)) => {
                if let Some(at) = repo.as_deref().map(std::path::Path::new) {
                    let shas: Vec<&str> = items.iter().filter_map(|i| i.strip_prefix("live:")).collect();
                    let tip = crate::commitproof::trunk_tip(at);
                    if let Some(out) = shas.iter().find(|sha| tip.as_deref().is_some_and(|tip| crate::commitproof::taken_out(at, sha, tip) == Some(true))) {
                        return Ok(say.fail(2, &format!("fab task {verb}: --after live:{out}: that landing was taken out of main, so it is not to come live; land it again and name the new commit. Nothing was written")));
                    }
                    let landed = shas.len() == items.len() && shas.iter().all(|sha| crate::commitproof::landed_for_row(at, &id, sha, by));
                    got.opts.insert("after_landed".into(), Value::from(landed));
                }
                got.opts.insert("after".into(), Value::from(items));
                if let Some(repo) = repo { got.opts.insert("after_repo".into(), Value::from(repo)); }
            }
            Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}. Nothing was written"))),
        }
    }
    let native = t.with_record_write(verb, |r| {
        r.refresh()?;
        r.full(&id)
    })?;
    let intent_update = verb == "update" && crate::update::correction(&got) == Some("intent");
    // A live native record wins with no legacy read. An intent correction on a row the native record holds, open or closed,
    // writes only that native row too: the intent stands on that row alone, and a newer routed
    // copy or an unread union must not hold back its correction. Else the routed union is read for every fenced verb, the
    // stand-down among them (task/6062: it once read the native record only, so it refused by name nearly every held row, the
    // ones that live in a project's own ledger), and `legacy::pick` decides where the write goes.
    let rows = if native.as_ref().is_some_and(|n| intent_update || !closed(n)) {
        None
    } else {
        match t.union_rows(&st) {
            Ok(rows) => Some(rows),
            Err(why) => return Ok(say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}"))),
        }
    };
    let home = legacy::pick(native.as_ref(), rows.as_ref().and_then(|u| u.get(&id)));
    if home == Home::Absent {
        return Ok(say.fail(2, &format!("fab task {verb}: no task {id} in the native record or the routed task union")));
    }
    if matches!(verb, "comment" | "handoff") {
        if let Some(asked) = flag(&got.opts, "project") {
            let asked = match crate::update::moved_project(t.root(), asked) {
                Ok(project) => project,
                Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}"))),
            };
            let row_project = native.as_ref().and_then(|r| Some(tagged_project(r)?.to_owned())).or_else(|| {
                rows.as_ref().and_then(|u| u.get(&id)).and_then(|r| tagged_project(r).map(str::to_owned))
            });
            let row_project = row_project.map(|have| Today::of(t.root()).name(&have).to_owned());
            if let Some(have) = row_project.filter(|have| !have.is_empty() && !have.eq_ignore_ascii_case(&asked)) {
                return Ok(say.fail(2, &format!("fab task {verb}: {id} is a row of {have}, not {asked}")));
            }
        }
    }
    // A BLOCKED says whom or what it waits for, and is not said again once that has answered (`resident::blockend`). One that
    // waits for a row, a commit or a time alone is written there too, so the free tick ends it.
    if verb == "comment" {
        let note = amend_note(verb, &got);
        let row = native.as_ref().filter(|_| home == Home::Native).or_else(|| rows.as_ref().and_then(|u| u.get(&id)));
        if let (Some(row), Some(reason)) = (row, fleetd_bones::row_block::block_said(&note)) {
            let owners = crate::owner::owner_names(&st);
            if let Some(why) = blockend::refusal(row, by, &note, &owners, &|name| roster.known(name) == Some(true)) {
                return Ok(say.fail(2, &format!("fab task comment: {why}")));
            }
            let words = if blockend::is_owner_guarded(row, &note, by, &owners) {
                Vec::new()
            } else {
                blockend::items_in(&reason)
            };
            if !words.is_empty() && home == Home::Native && fleetd_bones::row_block::after_wait(row).is_none() && crate::update::may_correct(t.root(), &st, row, by) {
                let union = t.union_rows(&st).ok();
                let words: Vec<&str> = words.iter().map(String::as_str).collect();
                // Words that do not judge as `--after` items stay the comment they are.
                if let Ok((items, repo)) = t.with_record_write(verb, |r| {
                    let row_of = |rid: &str| after::row_in(r, union.as_deref(), rid);
                    Ok(after::asked(Some(&id), &words, &row_of, &|sha| after::full_sha(cwd, sha), t.root(), cwd))
                })? {
                    got.opts.insert("after".into(), Value::from(items));
                    if let Some(repo) = repo { got.opts.insert("after_repo".into(), Value::from(repo)); }
                }
            }
        }
    }
    if home != Home::Native && (!crate::update::after_asked(&got).is_empty() || (verb == "update" && crate::update::unwait_asked(&got))) {
        return Ok(say.fail(2, &format!("fab task {verb}: {id} lives in a routed ledger; --after and --waits-for none write a native row only")));
    }
    if verb == "claim" && switch(&got.opts, "force") {
        if home != Home::Native {
            return Ok(say.fail(2, &format!("fab task claim: --force moves a native row; {id} lives in a legacy ledger, whose claim has no fence")));
        }
        return claim_forced(t, say, &id, by, &got);
    }
    if verb == "close" && st.seat_closes_own && amend_note(verb, &got).trim().is_empty() {
        let own = native.as_ref().filter(|r| {
            !closed(r)
                && s(r, "owner") == by
                && !r.get("observed").and_then(Value::as_object).is_some_and(|o| {
                    close::reverted(
                        o.get("rank").and_then(Value::as_str).unwrap_or(""),
                        o.get("evidence").and_then(Value::as_str).unwrap_or(""),
                    )
                })
        });
        if let Some((_, sha)) = own.and_then(|r| crate::finished::trunk_commit(r)) {
            got.text = vec![sha.to_owned()];
        }
    }
    let fold = (verb == "close").then(|| text::fold_named(&got.text.join(" "))).flatten().map(|target| fold_verdict(t, &st, &target, None));
    let note = amend_note(verb, &got);
    if verb == "comment" && door == Door::Cli {
        let owners = crate::owner::owner_names(&st);
        if !owners.iter().any(|n| n.eq_ignore_ascii_case(by)) {
            use fleetd_store::settings::products::{fleet_at, guard_modes};
            let modes = || guard_modes(&fleet_at(t.root()));
            match fleetd_infra::owner_wait::hand_back_at(&note, &owners, "fab task comment", modes, t.root(), by, true) {
                Err(refusal) => return Ok(say.fail(2, &refusal)),
                Ok(noted) => noted.iter().for_each(|n| say.err(n)),
            }
        }
    }
    let legacy_full = if home == Home::Legacy {
        match rows.as_ref().map(|u| u.full(&id)).transpose() {
            Ok(opt) => opt.flatten(),
            Err(why) => return Ok(say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}"))),
        }
    } else {
        None
    };
    let Some(row) = (match home {
        Home::Legacy => legacy_full.as_ref(),
        _ => native.as_ref(),
    }) else {
        return Ok(say.fail(2, &format!("fab task {verb}: task {id} moved; read it again")));
    };
    if let Some(what) = crate::update::correction(&got).filter(|_| verb == "update") {
        if what == "intent" && home == Home::Legacy {
            return Ok(say.fail(2, &format!("fab task update: {id} lives in a routed ledger; only a native row states an intent, and it is the only one the land door reads")));
        }
        let mood_ok = what == "ref"
            && crate::update::may_add_mood_ref(t.root(), &st, row, by, &crate::update::ref_asked(&got));
        let filer_ok = home == Home::Native
            && t.with_record_write(verb, |r| Ok(r.maker(&id).map(str::to_owned)))
                .ok()
                .flatten()
                .is_some_and(|maker| crate::update::filer_may_correct(Some(&maker), row, by, what));
        if !crate::update::may_correct(t.root(), &st, row, by) && !mood_ok && !filer_ok {
            return Ok(say.fail(2, &format!("fab task update: only the row's owner, its project's lead or the integrator may correct {id}'s {what}")));
        }
        if let Some(refused) = crate::commitproof::untracked_ref(t.root(), &st, row, &crate::update::ref_asked(&got)) {
            return Ok(say.fail(2, &format!("fab task update: {refused}")));
        }
        if what == "criteria" && home == Home::Legacy {
            return Ok(say.fail(2, &format!("fab task update: {id} lives in a routed ledger; --criterion and --replace-criterion write a native row only")));
        }
    }
    let closing = verb == "close" || (verb == "observed" && switch(&got.opts, "close"));
    let open = if home == Home::Legacy { legacy::open(row) } else { !closed(row) };
    let probe = row.get("intent").and_then(Value::as_str).and_then(fleetd_infra::intent::read) == Some("probe");
    let repo_flag = flag(&got.opts, "repo").map(std::path::PathBuf::from);
    let checkouts = |row: &crate::ledger::Row| {
        let project = crate::custodyserve::project_key(t.root(), tagged_project(row));
        let mut repos: Vec<std::path::PathBuf> = repo_flag.iter().cloned().collect();
        if let Some(project) = project.as_deref() {
            repos.extend(crate::commitproof::project_checkouts(t.root(), project, &st.union_fab_home));
        }
        repos
    };
    let typed = if verb == "comment" { amend_note(verb, &got) } else { note.clone() };
    let close_is_change = (verb == "comment" || closing)
        && typed.contains("fab task close task/")
        && selfclose::close_is_the_change(t.root(), &crate::git::Git { timeout: st.git_timeout }, &checkouts(row), row, &typed);
    let marked;
    let row = if close_is_change {
        let mut copy = row.clone();
        copy.insert(crate::resident::liveseen::CLOSE_IS_THE_CHANGE.into(), Value::Bool(true));
        marked = copy;
        &marked
    } else {
        row
    };
    // A probe ended by a chat row or a measurement has said what it learned, and its end date is its own due.
    if closing && open && probe && close::zero_cites_chat(&note) {
        got.opts.entry("learned").or_insert_with(|| Value::String(note.clone()));
        if let Some(due) = row.get("due").and_then(Value::as_f64) {
            got.opts.entry("ended").or_insert_with(|| Value::String(crate::clock::iso(due).chars().take(10).collect()));
        }
    }
    // Only the CLI rejects a bad optional cause. Report it before the command, never in
    // the ledger, even when the verdict or SEEN check stops us before the writer.
    let cause_fault = || close_cause_refusal(flag(&got.opts, "cause")).filter(|_| door == Door::Cli)
        .map_or(String::new(), |why| format!(" Also: {why}."));
    if closing && open && probe && verdict_of(&got.opts).is_none() {
        let why = if verb == "close" { close::owed_close(t, row, &got.opts, &note, &cause_fault()) } else { close::PROBE_VERDICT_OWED.to_owned() };
        say.gate = close::Gate::Probe;
        return Ok(say.fail(2, &format!("fab task close: {why}")));
    }
    if closing && open {
        if let Err(why) = close::second_time_runs(t, row, &note) {
            return Ok(say.fail(2, &format!("fab task {verb}: {why}")));
        }
        if !st.strict_close {
            let zero = close::zero_cites_chat(&note) || !text::commit_cited(&close::own_words(row, &note));
            if let Some(why) = close::false_alarm_refusal(row, &note, zero) {
                return Ok(say.fail(2, &format!("fab task {verb}: {why}")));
            }
        }
    }
    let decision = if !st.strict_close || !closing {
        None
    } else if !open {
        // Even an idempotent retry must not close a row reopened before the writer lock. A retry of this seat's own saved
        // close, note for note, owes no fresh commit proof when that close was zero-commit: only the exact saved note and
        // closer count, so a retry can never swap in new evidence.
        let saved = row.get("closed").is_some_and(|c| {
            c.get("by").and_then(Value::as_str) == Some(by) && c.get("why").and_then(Value::as_str) == Some(note.as_str())
        });
        let zero_commit = saved && close::zero_reason(&note);
        Some(close::Decision { row, proposal: None, way_out: String::new(), lead_word: None, zero_commit, confirms: false, project: None, self_close: None, expert_confirm: None, look: None })
    } else {
        match close::decide(t, close::CloseDoor { st: &st, cwd, legacy: home == Home::Legacy }, row, caller, by, &note, &got.opts) {
            Ok(d) => Some(d),
            Err(why) => {
                let mut why = why;
                if verb == "close"
                    && !why.contains(selfclose::NOT_LIVE_WAY)
                    && !why.contains("a different close proposal is pending")
                    && !close::is_who_refusal(&why)
                    && !close::faults_the_note(&why)
                {
                    let tail = close::refusal_tail(&got.opts, probe);
                    if let Some((fault, command)) = why.rsplit_once(" Ready: fab task close ")
                        .filter(|_| why.ends_with(&shlex_quote(close::SEEN_BLANK)))
                    {
                        // The SEEN judge already chose the commit (possibly the row's own).
                        why = format!("{fault}{} Ready: fab task close {command}", cause_fault());
                        if let Some(flags) = tail { why.push(' '); why.push_str(&flags); }
                    } else if !why.contains("Ready: ") {
                        why.push_str(&cause_fault());
                        let sha = close::first_close_sha(&t.chat_dir(), &close::own_words(row, &note));
                        let repair = close::refusal_note(row, &note, &mut why);
                        let typed = got.text.iter().map(|w| shlex_quote(w)).collect::<Vec<_>>().join(" ");
                        let bare = close::ready_for_note(row, repair, sha.as_deref(), None);
                        if bare != format!("Ready: fab task close {id} {typed}") {
                            why = format!("{why} {bare}");
                            if let Some(flags) = tail { why.push(' '); why.push_str(&flags); }
                        }
                    }
                }
                return Ok(say.fail(2, &format!("fab task {verb}: {why}")));
            }
        }
    };
    // The row's own criteria, quoted in the note, are neither a citation nor evidence (`close::own_words`).
    let own = if verb == "close" || verb == "observed" { close::own_words(row, &note) } else { String::new() };
    let mut proof_note = if closing {
        close::first_close_sha(&t.chat_dir(), &own)
            .map(|sha| if sha.bytes().all(|b| b.is_ascii_digit()) { format!("commit {sha}") } else { sha })
            .unwrap_or_else(|| own.clone())
    } else {
        own.clone()
    };
    if let Some(sc) = decision.as_ref().and_then(|d| d.self_close.as_ref()) {
        let existing = text::cited(&proof_note);
        let mut extra: Vec<&str> = Vec::new();
        if let Some(shas) = sc.get("shas").and_then(Value::as_array) {
            extra.extend(shas.iter().filter_map(Value::as_str));
        } else if let Some(sha) = sc.get("sha").and_then(Value::as_str) {
            extra.push(sha);
        }
        for sha in extra {
            if !existing.iter().any(|c| sha.starts_with(c) || c == sha) {
                if !proof_note.is_empty() {
                    proof_note.push(' ');
                }
                proof_note.push_str(sha);
            }
        }
    }
    let proof = if !decision.as_ref().is_some_and(|d| d.zero_commit) && text::commit_cited(&proof_note) {
        use crate::commitproof::{commit_proof, Purpose};
        let git = crate::git::Git { timeout: st.git_timeout };
        let purpose = match &decision {
            None => Purpose::Observation,
            Some(d) if d.look.is_some() => Purpose::LeadReview,
            Some(d) if d.self_close.is_some() => Purpose::Close,
            Some(d) if !open || d.lead_word.is_some() || d.confirms || d.proposal.is_some() || row.contains_key("close_proposal") => Purpose::LeadReview,
            Some(_) => Purpose::Close,
        };
        match commit_proof(t, row, &proof_note, cwd, flag(&got.opts, "repo"), &st, &git, purpose, Some(by)) {
            Ok(Some(proof)) => Some(proof),
            // Every cited token was a posted chat row: a close the zero-commit door already passed owes no commit.
            Ok(None) if decision.as_ref().is_some_and(|d| d.zero_commit) => None,
            Ok(None) => {
                say.gate = close::Gate::NoCommit;
                let next = if verb == "close" {
                    let mut why = format!(" A chat row is not a commit; if it met the criterion, use met-by chat:ROW.{}", cause_fault());
                    let repair = close::refusal_note(row, &note, &mut why);
                    let ready = close::ready_for_note(row, repair, None, close::refusal_tail(&got.opts, probe).as_deref());
                    format!("{why} {} {ready}", close::abandon_hint(&id))
                } else { format!(" {}", close::other_ends(&id)) };
                return Ok(say.fail(2, &format!("fab task {verb}: no verified commit.{next}")));
            }
            Err(why) if verb == "close" => {
                say.gate = close::Gate::Proof;
                let mut extra = cause_fault();
                let repair = close::refusal_note(row, &note, &mut extra);
                let tail = close::refusal_tail(&got.opts, probe);
                let cited = text::cited(&proof_note);
                let sha = cited.first().map(String::as_str);
                let next = close::citation_way_on(t.root(), &st, row, by, repair, sha, &why, tail.as_deref())
                    .unwrap_or_else(|| format!("{} {}", close::abandon_hint(&id), close::ready_for_note(row, repair, None, tail.as_deref())));
                return Ok(say.fail(2, &format!("fab task {verb}: {why}{extra} {next}")));
            }
            Err(why) => {
                say.gate = close::Gate::Proof;
                return Ok(say.fail(2, &format!("fab task {verb}: {why}")));
            }
        }
    } else { None };
    // The stand-down of a routed row asks the caller's grant again under the ledger's lock, as the native write does under the record's.
    let recheck = (proof.is_some() || decision.is_some() || verb == "standdown").then_some(raw_caller).flatten();
    // THE RANK THE DOOR MINTS (the sig-v2 epistemic-rank port): decided here, from the door and the proved caller
    // alone — never from anything the request carries. The machine door measured; the CLI door told, or ruled for
    // the owner/lead close over another seat's row. Every write restamps it, so a rank a record carries never
    // survives a seat's own write.
    let machine = door == Door::Machine;
    let observed_rank = if machine { "measured" } else { "told" };
    let closed_rank = if machine { "measured" } else if closing { close::close_rank(t.root(), &st, row, by) } else { "told" };
    let mut auth_refusal: Option<Refusal> = None;
    let mut state_change: Option<(Row, String, String)> = None;
    let mut written_row: Option<Row> = None;
    let mut not_done = false;
    let mut tell_owner: Option<(String, String)> = None;
    // Read before the record is held: the owner's cards are behind their own lock.
    let answered = verb == "update" && crate::update::labels_asked(&got) && t.row(&id)?.is_some_and(|row| crate::owner::answered(t, &row).unwrap_or(false));
    let look_check = (verb == "comment" && crate::close_proposal::can_apply_look_comment(row))
        .then(|| close::look_check_for(t, &st, row, by));
    let file_look = (verb == "comment" && amend_note(verb, &got).contains("git ")).then(|| {
        selfclose::file_look(t.root(), &crate::git::Git { timeout: st.git_timeout }, &checkouts(row), row, &amend_note(verb, &got))
    });
    let self_close_offer = (verb == "comment" && crate::resident::liveseen::is_proved_seen_comment(row, &amend_note(verb, &got)) && !closed(row))
        .then(|| selfclose::close_offer(t, t.root(), &st, row, by, &amend_note(verb, &got)))
        .flatten();
    let done = match (home, rows.as_deref()) {
        (Home::Legacy, Some(rows)) => legacy_write(t, &st, rows, verb, &id, by, &got, fold, proof, recheck, roster, &mut auth_refusal, decision.as_ref(), observed_rank, helper, &mut state_change, &mut written_row, &mut not_done),
        _ => crate::custody::Store::open(t.root(), &st).task_write(&id, by, verb, || {
            t.with_record_write(by, |record| {
                record.refresh()?;
                let done = match verb {
                    "claim" => claim(record, &id, by, &got.opts),
                    "standdown" => {
                        if let Err(refusal) = raw_caller.ok_or_else(|| Refusal::new("authentication_required"))
                            .and_then(|raw| roster.authorize(raw, "events.append"))
                        {
                            let reason = refusal.reason.to_owned();
                            auth_refusal = Some(refusal);
                            return Err(reason);
                        }
                        crate::update::standdown(record, &id, by, &got, caller.project_id)
                    }
                    "update" => {
                        let (done, tell) = crate::update::update(record, &id, by, &got, caller.project_id, roster, answered, helper)?;
                        tell_owner = tell;
                        Ok(done)
                    }
                    _ => amend(record, verb, &id, by, &got, caller, recheck, roster, &mut auth_refusal, fold, proof, decision.as_ref(), observed_rank, closed_rank, door, helper, look_check.as_ref(), file_look, close_is_change, self_close_offer, &mut state_change, &mut written_row),
                }?;
                let wrote = matches!(done, Done::Wrote(_) | Done::NotDone(_));
                Ok((done, wrote))
            })
        }),
    };
    if let Some(refusal) = auth_refusal {
        return Err(TaskError::Refused(refusal));
    }
    if let Some(d) = decision.as_ref().filter(|d| done.is_ok() && d.proposal.is_some()) {
        say.code = 3;
        let wait_why = d.proposal
            .as_ref()
            .and_then(|p| p.get("wait_reason"))
            .and_then(Value::as_str)
            .map(|why| format!("{why}; "))
            .unwrap_or_default();
        let read_back = t.row(&id).ok().flatten().map_or_else(String::new, |back| match s(&back, "state") {
            "" => s(&back, "status").to_owned(),
            st => st.to_owned(),
        });
        let state = if read_back.is_empty() { String::new() } else { format!("the record reads back: {read_back}; ") };
        let said = format!("{id} is a proposal, not a close; {wait_why}another expert of the project must repeat the close with the same evidence; {state}{}", d.way_out);
        say.out(&said);
        // Both ledgers have released their writers. A repeated proposal did not publish anything.
        if matches!(done, Ok(Done::Wrote(_))) {
            if let Some(poster) = t.folds.poster.get() {
                if let Err(why) = poster.post(crate::close_proposal::PUBLISHED, &id, Value::Null) {
                    eprintln!("{id}: proposal wake failed; the scheduled look still stands: {why}");
                }
            }
        }
        if let Some(line) = crate::close_proposal::wake_lead(t, row, d.project.as_deref(), &id, &said) {
            say.out(&line);
        }
        return Ok(say);
    }
    match done {
        Ok(Done::Wrote(mut message)) => {
            // Native claims already moved custody in the same transaction as the append.
            if home == Home::Legacy && verb == "claim" {
                let _ = t.with_custody(|c| c.actuator().moved(&id, by));
            }
            if home == Home::Native {
                if verb == "update" && !crate::update::clock_asked(&got) {
                    if let Some(notice) = crate::automeld::after_native(t, &st, &id, verb, by) {
                        message.push_str("\n  ");
                        message.push_str(&notice);
                    }
                } else if verb == "claim" {
                    let _ = crate::automeld::after_native(t, &st, &id, verb, by);
                }
            }
            if let Some((owner, dm_text)) = tell_owner {
                message.push_str("\n  ");
                message.push_str(&crate::handoff::post_with(t, &owner, &dm_text));
            }
            if verb == "comment" && fleetd_bones::row_block::unblocks(&serde_json::json!({"text": &note})) {
                let refused = written_row
                    .or_else(|| t.row(&id).ok().flatten())
                    .and_then(|row| crate::actuator::word_block(&row, t.root()).ok().flatten())
                    .and_then(|b| b.refused_unblock_by);
                if refused.as_deref().is_some_and(|who| who.eq_ignore_ascii_case(by.trim())) {
                    message.push_str("\n  stored, but it lifts nothing: this row stays BLOCKED. Only the row's owner, its lead, its project's lead, the integrator, or the owner may lift it.");
                }
            }
            if verb == "comment" {
                for line in crate::comment_ask::notify_comment(t, roster, row, &id, by, &note, machine) {
                    message.push_str("\n  ");
                    message.push_str(&line);
                }
                let git = crate::git::Git { timeout: st.git_timeout };
                let places = crate::brief::cited_places(&note);
                for line in crate::brief::verify_cited_places(&checkouts(row), &git, &places, &note, "the comment went in") {
                    message.push_str("\n  ");
                    message.push_str(&line);
                }
                for line in crate::brief::case_witness_notes(&note) {
                    message.push_str("\n  ");
                    message.push_str(&line);
                }
            }
            if let Some((changed_row, old_state, new_state)) = state_change {
                crate::owner::asks::notify_owner_ask_task_state(
                    t.root(),
                    t.chat.as_ref(),
                    &changed_row,
                    &old_state,
                    &new_state,
                    by,
                    &note,
                );
            }
            for line in closing.then(|| close::open_cases(row)).into_iter().flatten() {
                message.push_str("\n  ");
                message.push_str(&line);
            }
            say.out(&message);
        }
        Ok(Done::Unchanged(line)) => {
            say.out(&line);
        }
        Ok(Done::NotDone(why)) | Ok(Done::NotDoneUnchanged(why)) => {
            say.code = 3;
            say.out(&why);
        }
        Err(e) => {
            say.gate = close::Gate::Writer;
            return Ok(say.fail(2, &format!("fab task {verb}: {e}")));
        }
    }
    Ok(say)
}
