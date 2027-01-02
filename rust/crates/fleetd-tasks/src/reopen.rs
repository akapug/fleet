//! The write goes where every fenced write goes: under the custody store's writer lock and the record's writer lock,
//! stamped `reopen` like every other append (verbs::stamp), published against the row this call read (record::publish,
//! Expect::Row). A row whose state moved under the call is not written; the call says so.

use crate::argv::{self, Opt};
use crate::clock::now;
use crate::record::{closed, s, Expect, Row};
use crate::settings::Settings;
use crate::verbs::Say;
use crate::{Caller, Tasks};

/// The argparse table the flag guard and the help walk (argv.rs `parsed`) read for this verb, as every fenced verb's is.
pub(crate) const OPTS: &[Opt] = &[Opt("--because", "because", true, false)];

/// `fab task reopen ID [--because TEXT]`: the one call that opens a closed row again, for anybody.
pub(crate) fn reopen(t: &Tasks, args: &[String], caller: &Caller, cwd: Option<&str>) -> Result<Say, String> {
    let mut say = Say::default();
    if argv::asks_help(args) {
        say.out(REOPEN_USAGE);
        return Ok(say);
    }
    let got = match argv::parse(args, OPTS, false) {
        Ok(got) => got,
        Err(e) => return Ok(say.fail(2, &format!("fab task reopen: {e}"))),
    };
    let Some(id) = got.id else {
        return Ok(say.fail(2, REOPEN_USAGE));
    };
    if crate::verbs::goal_id(&id) {
        return Ok(say.fail(2, &format!("fab task reopen: use a full canonical task id, not a goal id: {id} is a goal, and reopen \
            takes a task/N row (fab task list shows them; fab task show {id} reads the goal)")));
    }
    let state = t.state_root();
    let asker = crate::verbs::Asker { root: t.root(), state: &state, seat: caller.name, cwd };
    let id = match t.with_record(|r| {
        r.refresh()?;
        Ok(crate::verbs::resolve_task_id(&id, r, &asker))
    }) {
        Ok(Ok(rid)) => rid,
        Ok(Err(why)) => return Ok(say.fail(2, &format!("fab task reopen: {why}"))),
        Err(why) => return Err(why),
    };
    let Some(by) = caller.name else {
        return Ok(say.fail(2, "fab task reopen: author UNKNOWN — no seat key was proved on this call. Nothing was written"));
    };
    let st = Settings::load(t.root())?;
    // The native record decides first: a live native row wins with no legacy read (the fenced door's own order).
    let native = t.with_record(|r| {
        r.refresh()?;
        r.full(&id)
    })?;
    let rows = match t.union_rows(&st) {
        Ok(rows) => Some(rows),
        Err(why) => return Ok(say.fail(2, &format!("fab task reopen: the canonical task fold is UNKNOWN: {why}"))),
    };
    let home = crate::legacy::pick(native.as_ref(), rows.as_ref().and_then(|u| u.get(&id)));
    if home == crate::legacy::Home::Absent {
        return Ok(say.fail(2, &format!("fab task reopen: no task {id} in the native record or the routed task union")));
    }
    // A routed row lives in a legacy ledger whose write is amended there under its own lock (legacy.rs); this release
    // reopens the native row, and says so by name rather than writing somewhere the gate does not read.
    if home != crate::legacy::Home::Native {
        return Ok(say.fail(2, &format!("fab task reopen: {id} lives in a routed ledger; this release reopens a native row only")));
    }
    let Some(row) = native.as_ref() else {
        return Ok(say.fail(2, &format!("fab task reopen: task {id} moved; read it again")));
    };
    if s(row, "kind") != "task" {
        return Ok(say.fail(2, &format!("fab task reopen: {id} is not a task row")));
    }
    if !closed(row) {
        say.out(&crate::verbs::said(&id, s(row, "state")));
        return Ok(say);
    }
    if let Err(why) = admit(t, &st, row, by) {
        return Ok(say.fail(2, &format!("fab task reopen: {why}")));
    }
    let because = crate::verbs::flag(&got.opts, "because").unwrap_or("").to_owned();
    let done = crate::custody::Store::open(t.root(), &st).task_write(&id, by, "reopen", || {
        t.with_record(|r| {
            r.locked(|r| {
                let current = r.full(&id)?.ok_or_else(|| format!("no task {id} in the native record"))?;
                if s(&current, "kind") != "task" {
                    return Err(format!("{id} moved while it was read; run it again"));
                }
                if !closed(&current) {
                    // Opened again between the read and the lock: the ask already holds, nothing is written.
                    return Ok((crate::verbs::said(&id, s(&current, "state")), false));
                }
                let at = now();
                let mut next = current.clone();
                if crate::close_proposal::provisional_look_owed(&current) {
                    crate::close_proposal::record_reopen_of_provisional(&mut next, by, None, &because, at);
                }
                next.insert("state".into(), serde_json::Value::from("open"));
                next.remove("close_proposal");
                next.remove(crate::handoff::HANDED_LAND);
                crate::resident::after::clear_wait(&mut next);
                crate::verbs::stamp(&mut next, "reopen", by, serde_json::Value::from(because.as_str()), at);
                next.insert("rev".into(), serde_json::Value::from(current.get("rev").and_then(serde_json::Value::as_u64).unwrap_or(0) + 1));
                next.insert("touched".into(), serde_json::Value::from(at));
                next.insert("reopen_at".into(), serde_json::Value::from(at));
                r.publish(next, Expect::Row(&current))?;
                Ok((format!("reopened {id}"), true))
            })
        })
    })?;
    say.out(&done);
    Ok(say)
}

/// The lead's-word classes: a row that names no criterion, and a row carrying the owner-ask label (the owner's own ask, the
/// label `resident::ownerwait::Knobs` reads). Both wait for the project's lead, whose call IS the word; the owner
/// the owner may also open them. Nobody else may, and the refusal names the lead and the one command.
fn admit(t: &Tasks, st: &Settings, row: &Row, by: &str) -> Result<(), String> {
    let id = s(row, "id");
    let no_criterion = row.get("criteria").and_then(serde_json::Value::as_array).is_none_or(|cs| cs.is_empty());
    let label = crate::resident::ownerwait::Knobs::of(&crate::resident::values(t.root())).label;
    let owner_ask = crate::resident::ownerwait::is_owner_ask(row, &label);
    if !no_criterion && !owner_ask {
        return Ok(());
    }
    let lacked = if owner_ask { "is the owner's own ask" } else { "names no criterion" };
    let lead = match crate::verbs::tagged_project(row).and_then(|p| t.project_lead(p).ok()) {
        Some(lead) => lead,
        None => {
            return Err(format!(
                "{id} {lacked}, so its reopening waits for a lead's word, and its project's lead is UNKNOWN; put the word to the lead: fab task comment {id} TEXT"
            ))
        }
    };
    let me = by.trim().to_lowercase();
    if lead.to_lowercase() == me || crate::owner::owner_names(st).contains(&me) {
        return Ok(());
    }
    Err(format!(
        "{id} {lacked}, so only a lead's word opens it again: ask {lead}, or have them run `fab task reopen {id}`"
    ))
}

/// The page `fab task reopen --help` prints, held beside TASK_USAGE's reopen clause (argv.rs help_lists_every_flag).
pub(crate) const REOPEN_USAGE: &str = "usage: fab task reopen ID [--because TEXT]\nOpens a closed row again in one call, for anybody: the row goes back to open and the reopening is counted (burndown `reopened`). A row that names no criterion, and a row carrying the owner-ask label, wait for a lead's word: only its project's lead, or the owner, may open them again.";
