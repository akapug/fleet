//! Native handoffs revise the owner under the custody fence, then the record CAS. Returning a forced claim can move
//! custody even when the nominal owner never changed. Notices run after both locks have been released.
//!
//! Two rules the oracle states and this keeps:
//! * a batch ("more than one id") refuses WHOLE with `voluntary owner handoff accepts exactly one task revision per act`
//!   when any named row's current owner is the actor — a batch does not quietly keep the id the actor already holds
//!   (`handoff_many`); and
//! * a batch sends ONE notice to the new owner (naming every row it took) and ONE to each previous holder (naming every
//!   row it gave up), never one DM per row.

mod rename;
pub use rename::{plan_seat_rename, SeatRenamePlan, SeatRenameUndo};

use crate::custody::Store;
use crate::legacy::{self, Home};
use crate::record::{closed, owner_of, s, Expect, Row};
use crate::settings::Settings;
use crate::text;
use crate::verbs::{self, Say, CLAIM_REF};
use crate::Caller;
use crate::Tasks;
use fleetd_infra::duty::Roster;
use serde_json::{json, Value};
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) fn may_move(root: &Path, st: &Settings, row: &Row, by: &str) -> bool {
    let me = by.trim().to_lowercase();
    if me.is_empty() {
        return false;
    }
    if owner_of(row).to_lowercase() == me {
        return true;
    }
    if !st.integrator_seat.is_empty() && st.integrator_seat.to_lowercase() == me {
        return true;
    }
    let Some(project) = verbs::tagged_project(row) else {
        return false;
    };
    let Ok(pop) = crate::lanes::projects(root) else {
        return false;
    };
    crate::lanes::lead_of(root, project, &pop, &st.lanes)
        .is_ok_and(|lead| lead.to_lowercase() == me)
}

/// The setting whose `task/N=PATH` words open protected files to a lane claimed for that task (rules/file_write.ts).
const WRITE_GRANTS: &str = "judge.authorized_write_paths";

fn write_granted(root: &Path, id: &str) -> bool {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let grants = Product::fleet(root, None, Catalog::shipped_fleet_arc()).lookup(WRITE_GRANTS, None)
        .and_then(|(v, _)| serde_json::from_str::<Value>(&fleetd_infra::pyjson::dumps(&v)).ok());
    let words = grants.as_ref().and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    words.filter_map(|w| w.split_once('=')).any(|(task, _)| task.trim() == id)
}

/// Why `by` may not put `row` in `to`'s hands, or None. A write grant opens protected files to who may move its task
/// (`work::task_shut`), so a move of such a row, by any verb, is asked of [`may_move`]: else a seat hands itself the task
/// and then claims it. A row no grant names moves as freely as ever.
pub(crate) fn grant_refusal(root: &Path, st: &Settings, row: &Row, by: &str, to: &str) -> Option<String> {
    let id = s(row, "id");
    if may_move(root, st, row, by) || !write_granted(root, id) {
        return None;
    }
    let owner = Some(owner_of(row)).filter(|o| !o.is_empty()).unwrap_or("nobody");
    Some(format!("{id} carries a write grant ({WRITE_GRANTS}), so only its owner ({owner}), its project's lead or the integrator may \
                  move it, and {by} is none of them. Nothing was written: ask one of them to run `fab task handoff {id} {to}`"))
}

const SENDER: &str = "goal-steps";

pub const UNTAKEN_STATES: [&str; 5] = ["Paused", "Cut off", "Parked", "Retired", "Archived"];

pub const DEAD_SEAT_STATES: [&str; 2] = ["Gone", "Archived"];

/// The sweep's author in the record (`may_move` lets the author lead every row); no notice is sent to it.
const SWEEP_BY: &str = "fleetd";
/// The notice's author the sweep's bulk handoff posts in its own name.
const SWEEP_NOTICED_BY: &str = "the daily sweep";

fn recipient_refusal(t: &Tasks, to: &str) -> Option<String> {
    if to.eq_ignore_ascii_case("unowned") {
        return None;
    }
    let state = t.seat_state(to)?;
    UNTAKEN_STATES.contains(&state.as_str()).then(|| {
        format!("{to} reads {state} (`fleet seat state {to}` says why): a resting, walled or parked seat takes no handed \
                 work. Hand it to a seat with room, or end its rest first")
    })
}

/// Whether `seat`'s record names the role expert. A record that does not read says nothing here.
fn is_expert(t: &Tasks, seat: &str) -> bool {
    let role = fleetd_seats::keycheck::recorded_role(t.root(), &t.seat_domain().state_root, seat);
    role.ok().flatten().as_deref() == Some("expert")
}

fn expert_note(t: &Tasks, to: &str, by: &str, moved: usize) -> Option<String> {
    if moved == 0 || to.eq_ignore_ascii_case(by) || !is_expert(t, to) {
        return None;
    }
    let (rows, them) = if moved == 1 { ("Is this row", "it") } else { ("Are these rows", "them") };
    Some(format!("note: {to} is an expert. {rows} in its area? If not, hand {them} to the expert of that area."))
}

pub(crate) const READS: [&str; 1] = ["because"];

/// `fab task handoff ID [ID...] SEAT [--because TEXT]` over the native record.
pub fn handoff(
    t: &Tasks,
    args: &[String],
    caller: &Caller,
    roster: &dyn Roster,
) -> Result<Say, String> {
    let say = Say::default();
    let (fields, words) = match crate::argv::take(args, &crate::argv::TASK_FLAGS) {
        Ok(taken) => taken,
        Err(e) => return Ok(say.fail(2, &format!("fab task handoff: {e}"))),
    };
    let mut foreign: Vec<&String> = fields.keys().filter(|k| !READS.contains(&k.as_str())).collect();
    foreign.sort();
    if !foreign.is_empty() {
        let named: Vec<String> = foreign
            .iter()
            .map(|k| format!("--{}", k.replace('_', "-")))
            .collect();
        let be = if foreign.len() == 1 { "is" } else { "are" };
        return Ok(say.fail(
            2,
            &format!(
                "fab task handoff: {} {be} not read by this verb\n{}",
                named.join(", "),
                crate::argv::TASK_USAGE
            ),
        ));
    }
    if let Some(stray) = words.iter().find(|w| w.starts_with('-')) {
        return Ok(say.fail(
            2,
            &format!("fab task handoff: unknown flag {stray}\n{}", crate::argv::TASK_USAGE),
        ));
    }
    if words.len() < 2 {
        return Ok(say.fail(
            2,
            &format!("fab task handoff: name the ID and the seat to hand it to\n{}", crate::argv::TASK_USAGE),
        ));
    }
    let Some(by) = caller.name else {
        return Ok(say.fail(
            2,
            "fab task handoff: author UNKNOWN: no seat key was proved on this call. Nothing was written",
        ));
    };
    let because = crate::verbs::flag(&fields, "because").map(|b| b.trim()).filter(|b| !b.is_empty());
    let to = words.last().expect("two words checked").clone();
    let tokens = &words[..words.len() - 1];
    let mut say = say;
    let to = match routed_name(t, &to) {
        Ok((to, note)) => {
            if let Some(note) = note {
                say.out(&note);
            }
            to
        }
        Err(why) => return Ok(say.fail(2, &format!("fab task handoff: {why}"))),
    };
    let to = match resolve_owner(roster, &to) {
        Ok(to) => to,
        Err(why) => return Ok(say.fail(2, &format!("fab task handoff: {why}"))),
    };

    let refused = recipient_refusal(t, &to);
    let st = Settings::load(t.root())?;
    // Resolve every id against one read of the native record, and capture which ids are live native rows.
    let (rids, native_snapshot) = t.with_record(|record| {
        record.refresh()?;
        let mut rids: Vec<String> = Vec::new();
        for token in tokens {
            let rid = match crate::verbs::resolve_task_id(token, record, t.root(), None) {
                Ok(rid) => rid,
                Err(why) => return Ok((Err(why), Vec::new())),
            };
            if !rids.contains(&rid) {
                rids.push(rid);
            }
        }
        let snap: Vec<(String, Option<Row>)> = rids
            .iter()
            .map(|rid| (rid.clone(), record.get(rid).cloned()))
            .collect();
        Ok((Ok(rids), snap))
    })?;
    let rids = match rids {
        Ok(rids) => rids,
        Err(why) => return Ok(say.fail(2, &format!("fab task handoff: {why}"))),
    };
    if let Some(why) = &refused {
        for rid in &rids {
            say.err(&format!("fab task handoff: {rid} did NOT move to {to}: {why}"));
        }
        say.code = 1;
        return Ok(say);
    }
    let need_union = native_snapshot
        .iter()
        .any(|(_, row)| row.as_ref().is_none_or(closed));
    let union_rows = if need_union {
        match t.union_rows(&st) {
            Ok(rows) => Some(rows),
            Err(why) => {
                return Ok(say.fail(
                    2,
                    &format!("fab task handoff: the canonical task fold is UNKNOWN: {why}"),
                ));
            }
        }
    } else {
        None
    };
    let mut legacy_ids: Vec<String> = Vec::new();
    let mut native_ids: Vec<String> = Vec::new();
    for (rid, native_row) in &native_snapshot {
        let legacy_row = union_rows.as_ref().and_then(|u| u.get(rid));
        if legacy::pick(native_row.as_ref(), legacy_row) == Home::Legacy {
            legacy_ids.push(rid.clone());
        } else {
            native_ids.push(rid.clone());
        }
    }
    if rids.len() == 1 && legacy_ids.len() == 1 {
        let rows = union_rows.as_ref().expect("union read for legacy id");
        let rid = &legacy_ids[0];
        return Ok(match legacy_handoff(t, &st, rows, rid, &to, by, because, Authority::Caller) {
            Ok(LegacyMoved::Unchanged(line)) => {
                say.out(&line);
                say
            }
            Ok(LegacyMoved::Moved { status, title }) => {
                say.out(&format!("{rid} handoff [{status}]"));
                say.out(&format!("  {}", tell_new_owner(t, &to, by, because, &[rid.as_str()], &format!("{rid} ({title})"))));
                if let Some(note) = expert_note(t, &to, by, 1) {
                    say.out(&note);
                }
                say
            }
            Err(why) => say.fail(2, &format!("fab task handoff: {why}")),
        });
    }
    if legacy_ids.is_empty() {
        let notice = Notice { because, why: &BTreeMap::new(), act: true };
        if rids.len() == 1 {
            let (rid, rec) = &native_snapshot[0];
            let Some(rec) = rec else {
                return Ok(say.fail(2, &format!("fab task handoff: no follow-through record {rid}")));
            };
            match move_native(t, &st, rec, &to, by, Authority::Caller, notice.of(rid, &to), crate::clock::now()) {
                Ok(Some(row)) => {
                    let _ = crate::automeld::after_native(t, &st, rid, "handoff", by);
                    say.out(&format!("{} {} [{}]", s(&row, "id"), s(&row, "ev"), s(&row, "state")));
                    say.out(&format!("  {}", tell(t, &row, by, because)));
                    if let Some(note) = expert_note(t, &to, by, 1) {
                        say.out(&note);
                    }
                }
                Ok(None) => say.out(&verbs::said(&format!("fab task handoff {rid}"), &format!("{to}'s"))),
                Err(why) => return Ok(say.fail(2, &format!("fab task handoff: {why}"))),
            }
            return Ok(say);
        }
        let (mut say, moved) = many(t, &st, &rids, &to, by, Authority::Caller, &notice)?;
        if let Some(note) = expert_note(t, &to, by, moved.len()) {
            say.out(&note);
        }
        return Ok(say);
    }
    let rows = union_rows.as_ref().expect("union read for legacy ids");
    let mut moved_legacy: Vec<(String, String)> = Vec::new();
    let mut err_ids: Vec<String> = Vec::new();
    for rid in &legacy_ids {
        match legacy_handoff(t, &st, rows, rid, &to, by, because, Authority::Caller) {
            Ok(LegacyMoved::Moved { status, title }) => {
                say.out(&format!("{rid} handoff [{status}]"));
                moved_legacy.push((rid.clone(), title));
            }
            Ok(LegacyMoved::Unchanged(line)) => {
                err_ids.push(rid.clone());
                say.err(&format!("fab task handoff: {rid} did NOT move to {to}: {line}"));
            }
            Err(why) => {
                err_ids.push(rid.clone());
                say.err(&format!("fab task handoff: {rid} did NOT move to {to}: {why}"));
            }
        }
    }
    let mut moved_native: Vec<Row> = Vec::new();
    if !native_ids.is_empty() {
        let notice = Notice { because, why: &BTreeMap::new(), act: false };
        let (nat, moved) = many(t, &st, &native_ids, &to, by, Authority::Caller, &notice)?;
        moved_native = moved;
        for line in nat.lines() {
            say.out(line);
        }
        for note in nat.notes() {
            say.err(note);
        }
        if nat.code != 0 {
            say.code = 1;
        }
    }
    if !moved_legacy.is_empty() || !moved_native.is_empty() {
        let ids: Vec<&str> = moved_legacy.iter().map(|(id, _)| id.as_str()).chain(moved_native.iter().map(|r| s(r, "id"))).collect();
        let entries: Vec<String> = moved_legacy.iter().map(|(id, title)| format!("{id} ({title})")).collect();
        let listed = [entries.join("; "), listing(&moved_native)].into_iter().filter(|l| !l.is_empty()).collect::<Vec<_>>().join("; ");
        say.out(&format!("  {}", tell_new_owner(t, &to, by, because, &ids, &listed)));
        if let Some(note) = expert_note(t, &to, by, ids.len()) {
            say.out(&note);
        }
    }
    if !err_ids.is_empty() {
        say.code = 1;
        if moved_legacy.is_empty() && native_ids.is_empty() {
            say.err(&format!(
                "fab task handoff: nothing moved; {} of {} ids did not",
                err_ids.len(),
                rids.len()
            ));
        }
    }
    Ok(say)
}

enum LegacyMoved {
    Moved { status: String, title: String },
    Unchanged(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Authority {
    Caller,
    Sweep,
}

#[allow(clippy::too_many_arguments)] // the record, settings, union, row, recipient, actor, reason and authority
fn legacy_handoff(
    t: &Tasks,
    st: &Settings,
    rows: &crate::union::Rows,
    rid: &str,
    to: &str,
    by: &str,
    because: Option<&str>,
    authority: Authority,
) -> Result<LegacyMoved, String> {
    let paths = crate::union::Paths::of(st)?;
    let (ledger, held) = legacy::home(rows, &paths, rid)?;
    let now = crate::clock::now();
    let note = because
        .map(|b| b.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let mut unchanged = false;
    let mut out_status = String::new();
    let mut out_title = String::new();
    let mut committed_row: Option<Row> = None;
    let wrote = t.legacy_amend(st, &ledger, &held, |prev| {
        if !legacy::open(prev) {
            return Err(format!("{rid} is {}; nothing to hand off", s(prev, "status")));
        }
        let old = s(prev, "owner").trim().to_owned();
        if old.eq_ignore_ascii_case(to) {
            unchanged = true;
            return Ok(None);
        }
        // The sweep chose a recipient from the owner's state and the project's lead before it took
        // the ledger lock. A later assignment or project change belongs to the next pass.
        if authority == Authority::Sweep && !rows.rows.get(rid).is_some_and(|seen| {
            owner_of(seen) == owner_of(prev) && verbs::tagged_project(seen) == verbs::tagged_project(prev)
        }) {
            return Err(format!("{rid} owner or project changed since the sweep read it"));
        }
        if authority == Authority::Caller && !may_move(t.root(), st, prev, by) {
            let shown_old = if old.is_empty() { "none" } else { old.as_str() };
            return Err(format!(
                "only the row owner ({shown_old}), project lead or integrator may hand {rid} off"
            ));
        }
        let text = format!(
            "handed from {} to {to}{}",
            if old.is_empty() { "nobody" } else { old.as_str() },
            if note.is_empty() { String::new() } else { format!(": {note}") }
        );
        let refs: Vec<Value> = prev
            .get("refs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|r| !r.as_str().is_some_and(|s| s.starts_with(CLAIM_REF)))
            .cloned()
            .collect();
        let mut comments: Vec<Value> = prev
            .get("comments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        comments.push(json!({"ts": now, "by": by, "text": text, "door": null}));
        let mut new = legacy::derived(prev, now);
        new.insert("owner".into(), Value::from(to));
        new.insert("custody_updated".into(), Value::from(now));
        new.insert("refs".into(), Value::Array(refs));
        new.insert("comments".into(), Value::Array(comments));
        crate::automeld::prepare(&mut new, "handoff", by, st);
        out_status = s(&new, "status").to_owned();
        out_title = s(&new, "title").to_owned();
        committed_row = Some(new.clone());
        Ok(Some(new))
    })?;
    if unchanged || !wrote {
        return Ok(LegacyMoved::Unchanged(verbs::said(
            &format!("fab task handoff {rid}"),
            &format!("{to}'s"),
        )));
    }
    if let Some(committed) = committed_row.as_ref() {
        let target = crate::automeld::LegacyTarget { ledger: &ledger, held: &held, rid };
        let _ = crate::automeld::after_legacy(t, st, &target, committed, "handoff", by);
    }
    Ok(LegacyMoved::Moved { status: out_status, title: out_title })
}

/// The one `[ACT]` notice a handoff call sends its new owner, naming every row it took (`listed`), and the line the caller
/// prints about it; nobody is told when the actor hands rows to itself.
fn tell_new_owner(t: &Tasks, to: &str, by: &str, because: Option<&str>, ids: &[&str], listed: &str) -> String {
    if to.eq_ignore_ascii_case(by) {
        return "you hold it yourself, so nobody is told".to_owned();
    }
    let because = because.map(|b| b.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|b| !b.is_empty());
    post_with(t, to, &act_text(ids, by, because.as_deref(), listed))
}

pub(crate) fn post_with(t: &Tasks, owner: &str, text: &str) -> String {
    let store = t.chat_store();
    let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
    let raw_room = fleetd_chat::store::dm_room(owner);
    let room = store.resolve_dm_target(&raw_room).unwrap_or(raw_room);
    // A machine row in a DM room reaches a seat's conversation only when it names the seat (fleetd_chat deliverable.rs).
    let addressed = fleetd_chat::store::address_dm_text(owner, text);
    match fleetd_chat::post::machine_row(&store, &room, SENDER, &addressed, seed.as_ref(), None) {
        Ok(row) => format!(
            "{owner} is told in its inbox (`fleet chat read --dm`), DM {}",
            row.id.unwrap_or_default()
        ),
        Err(why) => format!("{owner} is NOT told: the DM did not leave (ChatError: {why}); tell it yourself"),
    }
}

/// The name a handoff routes to, and the line saying so when it is not the name typed: the seat's current name after a
/// rename, or its cover while it rests, is walled or is gone and the setting names one (`who_is_now`). A name no record
/// knows stays as typed for the roster check to refuse by name; a record that does not read refuses, naming what.
fn routed_name(t: &Tasks, to: &str) -> Result<(String, Option<String>), String> {
    let to = to.trim();
    if to.eq_ignore_ascii_case("unowned") {
        return Ok((to.to_owned(), None));
    }
    match t.who_is_now(to) {
        Err(why) => Err(format!("who {} is now is UNKNOWN, so nothing was written: {why}", text::repr(to))),
        Ok(fleetd_seats::duty::Resolved::Unknown) => Ok((to.to_owned(), None)),
        Ok(fleetd_seats::duty::Resolved::Known(now)) => {
            let target = now.route_to().to_owned();
            let note = (!target.eq_ignore_ascii_case(to)).then(|| {
                if now.renamed() && target == now.current {
                    format!("{to} is now {target}: routed there")
                } else {
                    format!("{to} is now {} ({:?}): routed to its cover {target}", now.current, now.state)
                }
            });
            Ok((target, note))
        }
    }
}

fn resolve_owner(roster: &dyn Roster, to: &str) -> Result<String, String> {
    let to = to.trim();
    if to.to_lowercase() == "unowned" {
        return Ok(to.to_owned());
    }
    match roster.known(to) {
        None => Err(format!(
            "the seat roster is UNKNOWN, so owner {} can't be checked — nothing was written",
            text::repr(to)
        )),
        Some(false) => Err(format!(
            "owner {} is not a seat on the roster — name the seat that takes this",
            text::repr(to)
        )),
        Some(true) => Ok(to.to_owned()),
    }
}

/// Single, bulk, mixed and sweep writes all take custody before the record. The snapshot used for routing or
/// batch admission is also the CAS expectation: a later claim or owner change must not be overwritten.
#[allow(clippy::too_many_arguments)] // the record, settings, row, recipient, actor, authority, note and clock
fn move_native(
    t: &Tasks,
    st: &Settings,
    rec: &Row,
    to: &str,
    by: &str,
    authority: Authority,
    note: String,
    now: f64,
) -> Result<Option<Row>, String> {
    move_native_with_lander(t, st, rec, to, by, authority, note, None, now)
}

#[allow(clippy::too_many_arguments)]
fn move_native_with_lander(
    t: &Tasks,
    st: &Settings,
    rec: &Row,
    to: &str,
    by: &str,
    authority: Authority,
    note: String,
    lander: Option<&str>,
    now: f64,
) -> Result<Option<Row>, String> {
    let rid = s(rec, "id");
    if closed(rec) {
        return Err(format!("{rid} is {} — add it again to reopen", s(rec, "state")));
    }
    if let Some(why) = (authority == Authority::Caller).then(|| grant_refusal(t.root(), st, rec, by, to)).flatten() {
        return Err(why);
    }
    Store::open(t.root(), st).task_handoff(rid, by, to, || {
        let mut new = rec.clone();
        // A forced claim changes the exclusive mark, not `owner`. Returning it to the nominal owner is
        // therefore a real move. Retire its witness with the mark so a later plain claim stays ordinary.
        let mut released = false;
        if !s(rec, "force_receipt").is_empty() {
            if let Some(refs) = new.get_mut("refs").and_then(Value::as_array_mut) {
                let before = refs.len();
                refs.retain(|r| {
                    r.as_str().and_then(|r| r.strip_prefix(CLAIM_REF))
                        .is_none_or(|holder| holder.eq_ignore_ascii_case(to))
                });
                released = refs.len() != before;
            }
            if released {
                new.remove("force_receipt");
            }
        }
        if s(rec, "owner") == to && !released {
            // No publish CAS on this path: don't report "already yours" if a force won the lock first.
            return t.with_record(|record| {
                record.refresh()?;
                if record.get(rid) != Some(rec) {
                    return Err(format!("{rid} changed under this write; read it again"));
                }
                Ok((None, false))
            });
        }
        revise_owner(&mut new, to, by, note, now)?;
        match lander.map(str::trim).filter(|l| !l.is_empty()) {
            Some(lead) => { new.insert("lander".into(), Value::from(lead)); }
            None => { new.remove("lander"); }
        }
        new.insert("custody_updated".into(), Value::from(now));
        // Only a real handoff starts a fresh reminder clock, not a seat rename or its undo.
        for key in ["told", "led", "paged"] {
            new.insert(key.into(), Value::Null);
        }
        crate::automeld::prepare(&mut new, "handoff", by, st);
        let row = t.with_record(|record| record.locked(|r| r.publish(new, Expect::Row(rec))))?;
        Ok((Some(row), true))
    })
}

/// Shared owner revision: the state stays put, `rev` rises, `touched` moves.
fn revise_owner(row: &mut Row, to: &str, by: &str, note: String, now: f64) -> Result<(), String> {
    invariants(row)?;
    let rev = row.get("rev").and_then(Value::as_u64).unwrap_or(1);
    for (k, v) in [
        ("owner", Value::from(to)),
        ("touched", Value::from(now)),
        ("rev", Value::from(rev.checked_add(1).ok_or("task revision exhausted")?)),
    ] {
        row.insert(k.into(), v);
    }
    verbs::stamp(row, "handoff", by, Value::from(note), now);
    Ok(())
}

/// What a bulk handoff says about its rows: the batch's `--because`, a reason per row where the caller named one (the
/// daily sweep's dead-seat notice names each row's seat and verdict), and whether the [ACT] notice to the new owner is
/// posted here (the sweep posts its own notice in its own name, so it passes `act: false`).
struct Notice<'a> {
    because: Option<&'a str>,
    why: &'a BTreeMap<String, String>,
    act: bool,
}

impl Notice<'_> {
    fn of(&self, id: &str, to: &str) -> String {
        self.why
            .get(id)
            .cloned()
            .or_else(|| self.because.map(str::to_owned))
            .unwrap_or_else(|| format!("handed to {to}"))
    }
}

fn many(t: &Tasks, st: &Settings, rids: &[String], to: &str, by: &str, authority: Authority, notice: &Notice<'_>) -> Result<(Say, Vec<Row>), String> {
    let mut say = Say::default();
    // Release the snapshot lock before taking custody for any row.
    let rows = t.with_record(|record| {
        record.refresh()?;
        Ok(rids.iter().map(|rid| record.get(rid).cloned()).collect::<Vec<_>>())
    })?;
    if rows.iter().flatten().any(|r| s(r, "kind") == "task" && s(r, "owner") == by) {
        return Ok((
            say.fail(2, "fab task handoff: voluntary owner handoff accepts exactly one task revision per act"),
            Vec::new(),
        ));
    }
    let now = crate::clock::now();
    let mut errs: Vec<(String, String)> = Vec::new();
    let mut moved: Vec<Row> = Vec::new();
    let mut prev: Vec<(String, Vec<Row>)> = Vec::new();
    for (rid, rec) in rids.iter().zip(rows) {
        let Some(rec) = rec else {
            errs.push((rid.clone(), format!("no follow-through record {rid}")));
            continue;
        };
        match move_native(t, st, &rec, to, by, authority, notice.of(rid, to), now) {
            Ok(None) => errs.push((rid.clone(), format!("{to}'s already"))),
            Ok(Some(row)) => {
                let _ = crate::automeld::after_native(t, st, s(&row, "id"), "handoff", by);
                let old = s(&rec, "owner").to_owned();
                if !old.is_empty() && old != by && old != to {
                    match prev.iter_mut().find(|(o, _)| *o == old) {
                        Some((_, rows)) => rows.push(row.clone()),
                        None => prev.push((old, vec![row.clone()])),
                    }
                }
                moved.push(row);
            }
            Err(why) => errs.push((s(&rec, "id").to_owned(), why)),
        }
    }
    for row in &moved {
        say.out(&format!("{} {} [{}]", s(row, "id"), s(row, "ev"), s(row, "state")));
    }
    for (rid, why) in &errs {
        say.err(&format!("fab task handoff: {rid} did NOT move to {to}: {why}"));
    }
    // ONE notice to the new owner, naming every row it took (the single-id [ACT], batched); a call that also moved legacy
    // rows (`act` false) sends that one notice itself, naming both. The `listing`'s "due" part is a row's reason when the
    // caller named one (the sweep's: the seat it left and the verdict that seat reads).
    if notice.act && !moved.is_empty() && to != by {
        let ids: Vec<&str> = moved.iter().map(|r| s(r, "id")).collect();
        let listed: Vec<String> = moved.iter().map(|r| listing_for(r, notice.why)).collect();
        let text = act_text(&ids, by, notice.because, &listed.join("; "));
        say.out(&format!("  {}", post_with(t, to, &text)));
    }
    // ONE notice per previous holder, naming every row it gave up.
    for (owner, rows) in &prev {
        let ids: Vec<&str> = rows.iter().map(|r| s(r, "id")).collect();
        let listed: Vec<String> = rows.iter().map(|r| listing_for(r, notice.why)).collect();
        let text = fyi_text(&ids, to, notice.because, &listed.join("; "));
        say.out(&format!("  {}", post_with(t, owner, &text)));
    }
    if !errs.is_empty() && moved.is_empty() {
        say.err(&format!(
            "fab task handoff: nothing moved; {} of {} id{} did not",
            errs.len(),
            rids.len(),
            if rids.len() == 1 { "" } else { "s" }
        ));
        say.code = 1;
    } else if !errs.is_empty() {
        let mut names: Vec<&str> = errs.iter().map(|(r, _)| r.as_str()).collect();
        names.sort_unstable();
        say.err(&format!(
            "fab task handoff: {} of {} moved; {} did not: {}",
            moved.len(),
            rids.len(),
            errs.len(),
            names.join(", ")
        ));
        say.code = 1;
    }
    Ok((say, moved))
}

fn act_text(ids: &[&str], by: &str, because: Option<&str>, listed: &str) -> String {
    let many = ids.len() > 1;
    let head = format!(
        "[ACT] {} {} yours now: {} handed {} to you{}.",
        ids.join(", "),
        if many { "are" } else { "is" },
        by,
        if many { "them" } else { "it" },
        because.map(|b| format!(" ({b})")).unwrap_or_default()
    );
    format!("{head} {listed}")
}

fn fyi_text(ids: &[&str], to: &str, because: Option<&str>, listed: &str) -> String {
    let many = ids.len() > 1;
    let head = format!(
        "[FYI] {} {} no longer yours: {} took {} over{}.",
        ids.join(", "),
        if many { "are" } else { "is" },
        to,
        if many { "them" } else { "it" },
        because.map(|b| format!(" ({b})")).unwrap_or_default()
    );
    format!("{head} {listed}")
}

fn listing(rows: &[Row]) -> String {
    rows.iter()
        .map(|r| format!("{} ({})", s(r, "id"), sentence(r)))
        .collect::<Vec<_>>()
        .join("; ")
}

/// One row's `ID (...)` inside a notice: its reason where the caller named one (the sweep's dead-seat notice), else its
/// next step and due.
fn listing_for(row: &Row, why: &BTreeMap<String, String>) -> String {
    let tail = match why.get(s(row, "id")) {
        Some(w) => w.clone(),
        None => sentence(row),
    };
    format!("{} ({})", s(row, "id"), tail)
}

pub(crate) fn sentence(row: &Row) -> String {
    let step = verbs::label(row);
    let due = row.get("due").filter(|v| !v.is_null());
    match due {
        Some(v) => format!("{step}; due {}", clock_due(v)),
        None => {
            let recheck = row.get("recheck_s").and_then(Value::as_f64).unwrap_or(0.0);
            format!(
                "{step}; due none, recheck every {}",
                crate::clock::ago(-recheck).replace(" from now", "")
            )
        }
    }
}

fn clock_due(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_f64().map(crate::clock::iso).unwrap_or_default(),
        _ => String::new(),
    }
}

fn invariants(rec: &Row) -> Result<(), String> {
    let rid = s(rec, "id");
    let has_due = rec.get("due").is_some_and(|v| !v.is_null());
    let has_recheck = rec.get("recheck_s").is_some_and(|v| !v.is_null());
    if !has_due && !has_recheck {
        return Err(format!(
            "refused: that would leave {rid} with no due time and no recheck time"
        ));
    }
    if rec.get("check").is_some_and(|v| !v.is_null()) && !has_recheck {
        return Err("a check reruns on --recheck DUR; give one".to_owned());
    }
    if s(rec, "kind") == "task" && s(rec, "next").is_empty() {
        return Err("refused: a task needs its next act".to_owned());
    }
    Ok(())
}

fn tell(t: &Tasks, row: &Row, by: &str, because: Option<&str>) -> String {
    let rid = s(row, "id");
    if s(row, "owner") == by {
        return "you hold it yourself, so nobody is told".to_owned();
    }
    let text = format!(
        "[ACT] {rid} is yours now: {by} handed it to you{}. {}.",
        because.map(|b| format!(" ({b})")).unwrap_or_default(),
        sentence(row)
    );
    post_with(t, s(row, "owner"), &text)
}

pub fn hand_on(t: &Tasks, roster: &dyn Roster, measured: Option<&Path>, seen: &Value, to: &str, because: &str) -> Result<(), String> {
    let rid = seen["id"].as_str().unwrap_or_default();
    let from = seen.as_object().map_or("", crate::record::owner_of);
    match routed_name(t, to)? {
        (_, None) => {}
        (_, Some(note)) => return Err(note),
    }
    let to = resolve_owner(roster, to)?;
    if is_expert(t, &to) {
        return Err(format!("{to} is an expert: the mover hands it no row"));
    }
    if let Some(why) = recipient_refusal(t, &to) {
        return Err(why);
    }
    let row_project_raw = seen.get("project").and_then(Value::as_str)
        .or_else(|| seen.get("about").and_then(Value::as_str))
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let row_project = row_project_raw.map(|p| crate::custodyserve::project_key(t.root(), Some(p)).unwrap_or_else(|| p.to_owned()));
    let lending_facts = fleetd_seats::keycheck::recorded_lending_facts(t.root(), &t.seat_domain().state_root, &to)?;
    let to_project = lending_facts.as_ref().and_then(|(proj, _)| proj.as_deref())
        .map(|p| crate::custodyserve::project_key(t.root(), Some(p)).unwrap_or_else(|| p.to_owned()));
    let cross_project = match (&row_project, &to_project) {
        (Some(rp), Some(tp)) => rp != tp,
        _ => false,
    };
    let lander = if cross_project {
        if let Some(why) = lending_facts.as_ref().and_then(|(_, training)| training.as_deref()) {
            let proj = row_project_raw.unwrap_or("another project");
            return Err(format!("{to} cannot take {rid} of {proj}: {why} (record marks chats_to_training)"));
        }
        let proj = row_project_raw.unwrap_or_default();
        Some(t.project_lead(proj)?)
    } else {
        None
    };
    let cutoff = crate::resident::rowclock::began_cutoff(&crate::resident::values(t.root()), seen["priority"].as_str(), crate::clock::now());
    let because = match crate::resident::rowclock::started(t.root(), measured, seen.as_object().ok_or("the row did not read")?, cutoff)? {
        crate::resident::rowclock::Began::Stands(why) => return Err(format!("it was started: {why}")),
        crate::resident::rowclock::Began::Left(left) if left.is_empty() => because.to_owned(),
        crate::resident::rowclock::Began::Left(left) => {
            let who = if from.is_empty() { "somebody" } else { from };
            format!("{because}; {who} began it and left {}: look there before building", left.join(", "))
        }
    };
    let because = because.as_str();
    let st = Settings::load(t.root())?;
    let rec = t.with_record(|record| {
        record.refresh()?;
        Ok(record.get(rid).cloned())
    })?;
    let rec = rec.ok_or("it lives in its project's own ledger, not in this record")?;
    if Some(&rec) != seen.as_object() {
        return Err("it changed since the tick read it".to_owned());
    }
    let note = format!("{} to {to}: {because}", if from.is_empty() { "nobody" } else { from });
    let row = move_native_with_lander(t, &st, &rec, &to, SWEEP_BY, Authority::Sweep, note, lander.as_deref(), crate::clock::now())?.ok_or("it is that seat's already")?;
    let _ = crate::automeld::after_native(t, &st, rid, "handoff", SWEEP_BY);
    tell(t, &row, SWEEP_BY, Some(because));
    // A row nobody held has nobody to tell.
    if !from.is_empty() {
        post_with(t, from, &fyi_text(&[rid], &to, Some(because), &listing(std::slice::from_ref(&row))));
    }
    Ok(())
}

// ---- the daily dead-seat sweep ---------------------------------------------------------------------------------------

/// What one sweep pass did: the rows it moved and why each other row stayed (a dead seat's project lead is dead,
/// unresolvable or not on the roster), what the handoff said about them, and what the pass could not do (a lead not on
/// the roster, a resting lead, and what the writes refused).
#[derive(Debug, Default)]
pub struct SweepReport {
    pub moved: usize,
    /// The rows handed back to their seat because the rest that sent them to its lead has ended (`return_rested_rows`).
    pub returned: usize,
    /// Each row that stayed, with the reason its lead was not taken: a dead, unread or unresolvable lead, or the
    /// handoff door's refusal (a resting lead, a roster that did not read).
    pub stayed: Vec<(String, String)>,
    /// What the handoff's notice said (its [ACT] line and the line about the DM that left), and what it could not do.
    pub said: Vec<String>,
    pub why: Vec<String>,
}

/// LEDGER FOLLOW-ON ITEM (2): the daily sweep of rows a dead seat holds. Every open row whose owner reads Gone or
/// Archived (DEAD_SEAT_STATES), or rests on a person's order (`ordered_rest`: the owner's or a lead's rest, never a
/// derived one, a lifted one or one past its `until`; `seats.rest_rows_to` hold leaves those rows for its resume, and
/// `return_rested_rows` hands them back when the rest ends), is
/// handed to that row's project lead (the lead `may_move` resolves) through the bulk
/// handoff `many`, ONE notice per recipient, and the notice names the reason for every row: the seat it leaves and the
/// verdict that seat reads.
///
/// A seat proven stopped but not dead (Asleep, Crashed or Saved only) whose last live harness is older than
/// `tasks.stopped_seat_rows_h` is swept the same way, its carried-over rows too, and is handed nothing as a lead
/// (`stopped_past`): it takes no work, so the rows it holds otherwise wait on capacity nobody reads.
///
/// A CARRIED-OVER row (one that lives only in its own ledger of the routed union, `legacy::pick`) held by a Gone or
/// Archived seat goes to the same lead the same way, written in its own ledger as `fab task handoff` writes one
/// (`legacy_handoff`), never copied into the native record. A carried-over row whose dead owner has a rest standing
/// (or one that does not read) stays, and says why in `stayed`: only native rows are handed back when a rest ends
/// (`return_rested_rows`). A live or rested seat's carried-over rows are never moved. The land meter's pass
/// (fleetd-gates land/lander/meter.rs `dead_seat_sweep`) runs this through duty 8's task door on duty 5's clock,
/// with no land bound.
///
/// The row stays where no lead can be resolved (no `about`/`project` tag, no registry entry, no authored lead): a
/// guessed recipient is worse than a stale row. A lead that reads Gone/Archived, no verdict or is not on the roster is
/// left holding nothing new (`recipient_refusal`, `resolve_owner`). The record is read once and written per recipient
/// under its lock; a row whose write is refused stays and is reported, never retried within the pass.
pub fn dead_seat_sweep(t: &Tasks, roster: &dyn Roster) -> Result<SweepReport, String> {
    let st = Settings::load(t.root())?;
    let mut report = SweepReport::default();
    // The rows an ended rest sent to a lead go home first, so the hand-off below reads the record as they left it.
    return_rested_rows(t, &st, roster, &mut report)?;
    // One read of the record's open rows (each its id, owner and project tag). The record answers its rows newest first;
    // the sweep sorts them by id, so a lead is told of its rows in id order.
    let swept = |id: &str, r: &Row| (id.to_owned(), owner_of(r).to_owned(), verbs::tagged_project(r).unwrap_or_default().to_owned());
    let mut open = t.with_record(|record| {
        record.refresh()?;
        Ok(record.records().filter(|r| !closed(r) && !owner_of(r).is_empty()).map(|r| swept(s(r, "id"), r)).collect::<Vec<(String, String, String)>>())
    })?;
    // The carried-over rows: each open row that lives only in its own ledger of the routed union (`legacy::pick` reads it
    // Legacy), read with the record's lock free, as the handoff verb reads it. A union that does not read sweeps the
    // native record alone and says why.
    let carried = match t.union_rows(&st) {
        Ok(rows) => Some(rows),
        Err(why) => {
            report.why.push(format!("no carried-over row was swept: the routed task union is UNKNOWN ({why})"));
            None
        }
    };
    let mut carried_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(rows) = &carried {
        let routed = t.with_record(|record| Ok(legacy::routed_open(rows, record).filter(|(_, r)| !owner_of(r).is_empty()).map(|(id, r)| swept(id, r)).collect::<Vec<_>>()))?;
        carried_ids.extend(routed.iter().map(|(id, _, _)| id.clone()));
        open.extend(routed);
    }
    open.sort_by(|a, b| a.0.cmp(&b.0));
    // Every seat verdict the sweep reads is the task door's own (`Tasks::seat_state`, the word `fleet seat state` reads):
    // the owners' here, each lead's below, one read per seat, never under the record's lock.
    let owners: Vec<String> = open.iter().map(|(_, owner, _)| owner.clone()).collect();
    let seats = seat_states(t, owners);
    // Each owner not read dead is asked once whether it rests on a person's order (one rest record read per seat).
    let mut rests: BTreeMap<String, Option<String>> = BTreeMap::new();
    // Each dead owner of a carried-over row is asked once whether a rest stands on it (any rest, or one that does not
    // read): its carried-over rows wait for it, since only native rows are handed back when a rest ends.
    let mut standing: BTreeMap<String, Option<String>> = BTreeMap::new();
    let now = crate::clock::now();
    // Each owner and lead whose verdict reads stopped but not dead is asked once whether it has been stopped past
    // tasks.stopped_seat_rows_h (one slots memo and one rest record read per seat).
    let mut stopped: BTreeMap<String, Option<String>> = BTreeMap::new();
    // Each project's lead is read once (the authored team is a read per project), as is each lead's verdict.
    let mut leads: BTreeMap<String, Result<String, String>> = BTreeMap::new();
    let mut lead_verdicts: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut recipients: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    // Resolve candidate project leads first so any lead verdicts not already in `seats` are read in ONE batch walk.
    struct SweepRow<'a> {
        id: &'a str,
        owner: &'a str,
        project: &'a str,
        state: String,
        lead: Result<String, String>,
    }
    let mut resolved_rows: Vec<SweepRow<'_>> = Vec::new();
    let mut missing_leads: BTreeSet<String> = BTreeSet::new();
    for (id, owner, project) in &open {
        // A verdict that did not read is UNKNOWN, never dead; an ordered rest is read from its own record either way.
        let carried_row = carried_ids.contains(id);
        // A seat stopped past tasks.stopped_seat_rows_h takes no work, so it is swept like a dead one, its carried-over rows
        // too (`stopped_past`, which leaves a rested seat to its rest).
        let long_stopped = match seats.get(owner) {
            Some(Some(state)) if !dead(state) => {
                stopped.entry(owner.clone()).or_insert_with(|| stopped_past(t, &st, owner, state, now)).clone()
            }
            _ => None,
        };
        let state = if let Some(phrase) = long_stopped {
            phrase
        } else {
            match seats.get(owner) {
                Some(Some(state)) if dead(state) => {
                    if carried_row {
                        let rest = standing.entry(owner.clone()).or_insert_with(|| {
                            let read = fleetd_seats::wake::read::rest_record(t.root(), owner);
                            fleetd_seats::wake::policy::standing_rest(&read, owner, now, false, &fleetd_seats::wake::rest::owner_names(t.root()))
                        });
                        if let Some(why) = rest {
                            report.stayed.push((id.to_owned(), format!("its owner {owner} is {state}, and {why}")));
                            continue;
                        }
                    }
                    format!("is {state}")
                }
                // A live or rested seat's carried-over rows stay put: the rest hand-off and its return read the native record.
                _ if carried_row => continue,
                _ => match rests.entry(owner.clone()).or_insert_with(|| ordered_rest(t, &st, owner)) {
                    Some(rest) => rest.clone(),
                    None => continue,
                },
            }
        };
        // The lead of the row's project (`about`, else `project`), as `may_move` reads it.
        let lead = match project.is_empty() {
            true => Err("the row names no project".to_owned()),
            false => match leads.entry(project.clone()) {
                Entry::Occupied(hit) => hit.get().clone(),
                Entry::Vacant(slot) => slot.insert(
                    crate::lanes::projects(t.root()).and_then(|pop| crate::lanes::lead_of(t.root(), project, &pop, &st.lanes)),
                ).clone(),
            },
        };
        if let Ok(ref lead_name) = lead {
            if !lead_name.eq_ignore_ascii_case(owner) && !seats.contains_key(lead_name) {
                missing_leads.insert(lead_name.clone());
            }
        }
        resolved_rows.push(SweepRow {
            id: id.as_str(),
            owner: owner.as_str(),
            project: project.as_str(),
            state,
            lead,
        });
    }
    if !missing_leads.is_empty() {
        let missing_vec: Vec<String> = missing_leads.into_iter().collect();
        lead_verdicts.extend(t.seat_states_batch(&missing_vec));
    }
    for SweepRow { id, owner, project, state, lead } in resolved_rows {
        let lead = match lead {
            Ok(lead) if !lead.eq_ignore_ascii_case(owner) => lead,
            Ok(_) => {
                report.stayed.push((id.to_owned(), format!("its project {project} lead is {owner} itself, which {state}")));
                continue;
            }
            Err(why) => {
                report.stayed.push((id.to_owned(), why));
                continue;
            }
        };
        let lead_read = seats
            .get(&lead)
            .cloned()
            .or_else(|| lead_verdicts.get(&lead).cloned())
            .flatten();
        match lead_read.as_deref() {
            None => report.stayed.push((id.to_owned(), format!("its project {project} lead {lead} reads no verdict"))),
            Some(reads) if dead(reads) => {
                report.stayed.push((id.to_owned(), format!("its project {project} lead {lead} reads {reads}")));
            }
            Some(reads) => match stopped.entry(lead.clone()).or_insert_with(|| stopped_past(t, &st, &lead, reads, now)) {
                Some(phrase) => report.stayed.push((id.to_owned(), format!("its project {project} lead {lead} {phrase}"))),
                None => recipients
                    .entry(lead.clone())
                    .or_default()
                    .push((id.to_owned(), lead_reason(owner, &state, &lead))),
            },
        }
    }
    for (lead, rows) in recipients {
        // The lead is handed what a handoff door hands: a roster seat, never a resting lead and never an unread roster.
        let to = match resolve_owner(roster, &lead) {
            Ok(to) => to,
            Err(e) => {
                report.why.push(format!("{} held by {} were not moved: {e}", ids_of(&rows), lead));
                continue;
            }
        };
        if let Some(why) = recipient_refusal(t, &to) {
            report.why.push(format!("{} held by {} were not moved: {why}", ids_of(&rows), lead));
            continue;
        }
        let (kept, native): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(id, _)| carried_ids.contains(id));
        let ids: Vec<String> = native.iter().map(|(id, _)| id.clone()).collect();
        let reasons: BTreeMap<String, String> = native.into_iter().chain(kept.iter().cloned()).collect();
        // The sweep sends its own single [ACT] notice after the batch, naming only the rows that moved.
        let mut moved_ids: Vec<String> = Vec::new();
        let mut listed: Vec<String> = Vec::new();
        if !ids.is_empty() {
            let notice = Notice { because: None, why: &reasons, act: false };
            let (say, moved) = many(t, &st, &ids, &to, SWEEP_BY, Authority::Sweep, &notice)?;
            report.moved += moved.len();
            report.said.extend(say.lines().iter().cloned());
            report.why.extend(say.notes().iter().cloned());
            moved_ids.extend(moved.iter().map(|r| s(r, "id").to_owned()));
            listed.extend(moved.iter().map(|r| listing_for(r, &reasons)));
        }
        // A carried-over row moves in its own ledger, as the handoff verb moves one: no native copy is made.
        for (id, why) in carried.as_ref().map(|_| kept.iter()).into_iter().flatten() {
            let Some(union) = carried.as_ref() else { break };
            match legacy_handoff(t, &st, union, id, &to, SWEEP_BY, Some(why), Authority::Sweep) {
                Ok(LegacyMoved::Moved { status, .. }) => {
                    report.moved += 1;
                    report.said.push(format!("{id} handoff [{status}]"));
                    listed.push(format!("{id} ({why})"));
                    moved_ids.push(id.clone());
                }
                Ok(LegacyMoved::Unchanged(line)) => report.stayed.push((id.clone(), line)),
                Err(e) => report.why.push(format!("{id} held by {lead} was not moved: {e}")),
            }
        }
        if !moved_ids.is_empty() {
            let ids: Vec<&str> = moved_ids.iter().map(String::as_str).collect();
            let text = act_text(&ids, SWEEP_NOTICED_BY, None, &listed.join("; "));
            report.said.push(post_with(t, &to, &text));
        }
    }
    Ok(report)
}

/// The ids of `rows`, as the report names them.
fn ids_of(rows: &[(String, String)]) -> String {
    rows.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ")
}

/// Each owner's seat verdict (`fleet seat state`'s word), read in ONE batch census walk across all unique owners;
/// an owner whose verdict did not read is absent.
fn seat_states(t: &Tasks, owners: impl IntoIterator<Item = impl AsRef<str>>) -> BTreeMap<String, Option<String>> {
    let unique: Vec<String> = owners.into_iter().map(|o| o.as_ref().to_owned()).collect::<BTreeSet<_>>().into_iter().collect();
    t.seat_states_batch(&unique)
}

/// Whether a seat's verdict reads dead: Gone or Archived (DEAD_SEAT_STATES), any case.
fn dead(state: &str) -> bool {
    DEAD_SEAT_STATES.iter().any(|w| w.eq_ignore_ascii_case(state.trim()))
}

/// The sweep's phrase for a seat that takes no work although it is not dead (`tasks.stopped_seat_rows_h`): its verdict reads
/// proven stopped (Asleep, Crashed or Saved only, `fleetd_seats::state::proven_stopped`) and the resident last counted a
/// live harness of it (its slots memo's stamp, `custodyserve::slots_memo_at`) longer ago than the setting. Its rows go to
/// the project lead as a Gone seat's do, and such a lead is handed none. None inside the window, for a seat with no slots
/// memo (when it stopped is UNKNOWN, never long ago), for one under a standing rest (`seats.rest_rows_to` owns a rested
/// seat's rows and their return), and whenever the setting is 0.
fn stopped_past(t: &Tasks, st: &Settings, seat: &str, state: &str, now: f64) -> Option<String> {
    let window = st.stopped_seat_rows_h * 3600.0;
    if window <= 0.0 || dead(state) || !fleetd_seats::state::proven_stopped(state) {
        return None;
    }
    let at = crate::custodyserve::slots_memo_at(t.root(), seat)?;
    if now - at < window {
        return None;
    }
    let rest = fleetd_seats::wake::read::rest_record(t.root(), seat);
    if fleetd_seats::wake::policy::standing_rest(&rest, seat, now, false, &fleetd_seats::wake::rest::owner_names(t.root())).is_some() {
        return None;
    }
    Some(format!(
        "is {}, with no live harness for {} ({} {})",
        state.trim(),
        fleetd_bones::seat_passes::format_span(now - at),
        crate::settings::STOPPED_SEAT_ROWS_H,
        st.stopped_seat_rows_h
    ))
}

/// The words between a seat and its rest-giver in the sweep's hand-off note (`ordered_rest`): `rests on X's order`.
const RESTS_ON: &str = "rests on ";
/// The tail of every sweep hand-off note, after the lead's name.
const LEAD_TAIL: &str = " is its project lead";
/// The revision kinds that move a row's custody: a hand-off, a claim, and a placement on (or move to) a seat. A comment, an
/// update, an observation or a revise is none, so a row the lead only read or noted is still the sweep's to return.
const CUSTODY_EVS: [&str; 4] = ["handoff", "claim", "place", "move"];

/// Whether `ev` moves a row's custody (`add` or `CUSTODY_EVS`): used by `Record`'s incremental fold to track the
/// latest custody revision without re-reading history slots from disk.
pub(crate) fn is_custody_ev(ev: &str) -> bool {
    ev == "add" || CUSTODY_EVS.contains(&ev)
}

/// If `row` is a sweep ordered-rest hand-off, the `(seat, lead)` pair it took the row from and gave it to.
pub(crate) fn sweep_rest_handoff(row: &Row) -> Option<(&str, &str)> {
    (s(row, "ev") == "handoff" && s(row, "by") == SWEEP_BY)
        .then(|| rest_hand_off(s(row, "note")))
        .flatten()
}

/// The note the sweep's hand-off writes on each row it gives a lead: the seat it leaves, that seat's state, the lead.
fn lead_reason(owner: &str, state: &str, lead: &str) -> String {
    format!("its owner {owner} {state}; {lead}{LEAD_TAIL}")
}

/// The seat an ordered rest's hand-off took a row from and the lead it gave it to, read back from that hand-off's note
/// (`lead_reason` over `ordered_rest`), or None for any other note: a dead seat's hand-off is never undone here.
fn rest_hand_off(note: &str) -> Option<(&str, &str)> {
    let (seat, rest) = note.strip_prefix("its owner ")?.split_once(' ')?;
    let (state, tail) = rest.rsplit_once("; ")?;
    let lead = tail.strip_suffix(LEAD_TAIL)?;
    (state.starts_with(RESTS_ON) && !seat.is_empty() && !lead.is_empty()).then_some((seat, lead))
}

/// The return half of the ordered-rest hand-off. An open row goes back to seat X when: 1. its latest custody
/// revision (`CUSTODY_EVS`, or its `add`) is the sweep's own hand-off for X's ordered rest (`rest_hand_off`); a
/// comment, update or observation after it does not count; 2. its owner is still the lead that hand-off gave it to;
/// and 3. X's verdict read and is not dead, and X's rest record reads and stands as no ordered rest (lifted, past
/// its `until`, absent, or a derived one since). A record or verdict that does not read is UNKNOWN and moves
/// nothing.
///
/// The rows go through the bulk hand-off `many` as the sweep (`SWEEP_BY`), ONE [ACT] notice per seat naming every row
/// and its reason, and the door's own refusals (a seat off the roster, one that reads resting or walled) leave them with
/// the lead and say why. A rest's end writes its record, so the land meter's clock sweeps on its next pass
/// (`rests_changed_since`); a rest whose `until` passed writes nothing and returns on the sweep's cadence.
fn return_rested_rows(t: &Tasks, st: &Settings, roster: &dyn Roster, report: &mut SweepReport) -> Result<(), String> {
    // One in-memory read of the fold's active ordered-rest hand-offs (maintained incrementally in `Record::fold_row`),
    // so steady-state sweeps read 0 B from `follow.jsonl` instead of re-reading every commented row's history from disk.
    let mut swept: Vec<(String, String)> = t.with_record(|record| {
        record.refresh()?;
        let mut out = Vec::new();
        for (id, (seat, lead)) in record.rest_handoffs() {
            let Some(row) = record.get(id) else { continue };
            if closed(row) || owner_of(row).is_empty() {
                continue;
            }
            if owner_of(row).eq_ignore_ascii_case(lead) && !seat.eq_ignore_ascii_case(lead) {
                out.push((id.to_owned(), seat.to_owned()));
            }
        }
        Ok(out)
    })?;
    if swept.is_empty() {
        return Ok(());
    }
    // The record answers its rows in no fixed order; a seat is told of its rows in id order, as the hand-off tells a lead.
    swept.sort();
    let seats = seat_states(t, swept.iter().map(|(_, seat)| seat.clone()));
    let mut home: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut rested: BTreeMap<String, bool> = BTreeMap::new();
    for (id, seat) in swept {
        if !matches!(seats.get(&seat), Some(Some(state)) if !dead(state)) {
            continue;
        }
        let back = *rested.entry(seat.clone()).or_insert_with(|| match fleetd_seats::wake::read::rest_record(t.root(), &seat) {
            fleetd_seats::wake::Reader::Read(rec) => !fleetd_seats::wake::rest::ordered(&rec, crate::clock::now()),
            fleetd_seats::wake::Reader::Absent => true,
            _ => false,
        });
        if back {
            home.entry(seat).or_default().push(id);
        }
    }
    for (seat, ids) in home {
        let to = match resolve_owner(roster, &seat) {
            Ok(to) => to,
            Err(e) => {
                report.why.push(format!("{} were not returned to {seat}: {e}", ids.join(", ")));
                continue;
            }
        };
        if let Some(why) = recipient_refusal(t, &to) {
            report.why.push(format!("{} were not returned to {seat}: {why}", ids.join(", ")));
            continue;
        }
        let reason = format!("its rest ended; it returns to {to}, from whom the sweep took it");
        let reasons: BTreeMap<String, String> = ids.iter().map(|id| (id.clone(), reason.clone())).collect();
        let notice = Notice { because: None, why: &reasons, act: false };
        let (say, moved) = many(t, st, &ids, &to, SWEEP_BY, Authority::Sweep, &notice)?;
        report.returned += moved.len();
        report.said.extend(say.lines().iter().cloned());
        report.why.extend(say.notes().iter().cloned());
        if !moved.is_empty() {
            let ids: Vec<&str> = moved.iter().map(|r| s(r, "id")).collect();
            let listed: Vec<String> = moved.iter().map(|r| listing_for(r, &reasons)).collect();
            report.said.push(post_with(t, &to, &act_text(&ids, SWEEP_NOTICED_BY, None, &listed.join("; "))));
        }
    }
    Ok(())
}

/// How a row's note names `seat`'s state when it rests on a person's order (`fleetd_seats::wake::rest::ordered`), or
/// None: no rest, a derived, lifted or expired one, a record that does not read (UNKNOWN never moves a row), or
/// `seats.rest_rows_to` hold (the rows wait for its resume, as its addressed chat rows do).
fn ordered_rest(t: &Tasks, st: &Settings, seat: &str) -> Option<String> {
    if st.rest_rows_to.trim() != "lead" {
        return None;
    }
    match fleetd_seats::wake::read::rest_record(t.root(), seat) {
        fleetd_seats::wake::Reader::Read(rec) if fleetd_seats::wake::rest::ordered(&rec, crate::clock::now()) => {
            Some(format!("{RESTS_ON}{}'s order", rec.by))
        }
        _ => None,
    }
}

/// Whether any seat's rest record was written after `since` (epoch seconds): the land meter's clock sweeps at once on
/// it, so a rest a person orders hands its rows over on the next pass rather than at the sweep's cadence. A rest
/// directory that does not read answers false; the cadence still sweeps.
pub fn rests_changed_since(t: &Tasks, since: f64) -> bool {
    let dir = fleetd_seats::lifecycle::rest_dir(t.root());
    let mtime = |m: std::fs::Metadata| m.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
    if std::fs::metadata(&dir).ok().and_then(mtime).is_some_and(|at| at > since) {
        return true;
    }
    std::fs::read_dir(&dir).is_ok_and(|entries| entries.flatten().any(|e| e.metadata().ok().and_then(mtime).is_some_and(|at| at > since)))
}


#[cfg(test)]
mod legacy_handoff_tests {
    use super::*;
    use serde_json::json;

    struct TestRoster;
    impl Roster for TestRoster {
        fn known(&self, name: &str) -> Option<bool> {
            Some(["walled-seat", "claude-seat", "other-seat", "lead-seat", "integrator-seat"].contains(&name))
        }
    }

    #[test]
    fn handoff_of_union_only_row_writes_owner_in_own_ledger_drops_claim_and_mints_no_native_shadow() {
        let dir = std::env::temp_dir().join(format!("g5-legacy-handoff-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        let tool_dir = fab.join("astool");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&tool_dir).unwrap();
        let own_ledger = tool_dir.join("tasks.jsonl");
        let routes = json!({
            "schema": 1,
            "kind": "fab-ledger-routes",
            "projects": {
                "astool": {
                    "prefix": "astool",
                    "keep_numbers": false,
                    "org": "testorg",
                    "ledger": own_ledger.to_string_lossy(),
                    "aliases": {},
                    "archive": null,
                    "switched": "2026-12-01T00:00:00Z",
                    "proof": "test"
                }
            }
        });
        std::fs::write(global.join("ledger-routes.json"), serde_json::to_vec(&routes).unwrap()).unwrap();
        std::fs::write(global.join("tasks.jsonl"), b"").unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let row = json!({
            "id": "demo/101", "status": "open", "title": "union-only task",
            "owner": "walled-seat", "refs": ["claimed:claude-seat", "keep:ref"]
        });
        std::fs::write(&own_ledger, format!("{row}\n")).unwrap();

        let t = Tasks::open(&dir);
        let caller = Caller { principal_id: "p-w", name: Some("walled-seat"), project_id: None, session_id: None };
        let args: Vec<String> = ["demo/101", "claude-seat", "--because", "walled"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let say = handoff(&t, &args, &caller, &TestRoster).unwrap();
        assert_eq!(say.code, 0, "union-only row handoff must succeed: {:?}", say.notes());
        assert!(say.lines().iter().any(|l| l.contains("demo/101 handoff [open]")), "{:?}", say.lines());
        assert!(say.lines().iter().any(|l| l.contains("claude-seat is told in its inbox")), "{:?}", say.lines());

        // 1. Owner moved in its own ledger and claimed:* mark dropped (other refs preserved).
        let text = std::fs::read_to_string(&own_ledger).unwrap();
        let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(last["owner"], "claude-seat");
        assert_eq!(last["refs"], json!(["keep:ref"]));

        // 2. No native shadow was minted in follow.jsonl.
        let follow = dir.join("follow.jsonl");
        let native_text = std::fs::read_to_string(&follow).unwrap_or_default();
        assert!(native_text.trim().is_empty(), "must mint no native shadow: {native_text:?}");

        // 3. New owner received the [ACT] DM in its inbox (via the canonical chat store reader, addressed with @seat).
        let st = Settings::load(&dir).unwrap();
        let store = t.chat_store();
        let dm_path = store.room_path(&fleetd_chat::store::dm_room("claude-seat"));
        let dm_text = std::fs::read_to_string(&dm_path).expect("DM written to claude-seat inbox");
        assert!(dm_text.contains("@claude-seat [ACT] demo/101 is yours now: walled-seat handed it to you (walled)"), "{dm_text}");

        // 4. `fab task show` and paused-work merged sweep agree on the moved owner.
        let show = crate::verbs::task(&t, "show", &["demo/101".to_owned()], &caller, &TestRoster, None).unwrap();
        assert_eq!(show.code, 0, "{:?}", show.notes());
        assert!(show.lines().iter().any(|l| l.contains("owner") && l.contains("claude-seat")), "{:?}", show.lines());
        let u = t.union_rows(&st).unwrap();
        let owned = t.with_record(|rec| Ok(crate::paused::merged_open_owned(rec, Some(&u)))).unwrap();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].1, "claude-seat");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_owner_claimant_cannot_hand_off_union_only_row() {
        let dir = std::env::temp_dir().join(format!("g5-legacy-handoff-deny-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let ledger = global.join("tasks.jsonl");
        let row = json!({
            "id": "task/902", "status": "open", "title": "union-only task",
            "owner": "walled-seat", "refs": ["claimed:claude-seat"]
        });
        std::fs::write(&ledger, format!("{row}\n")).unwrap();
        let before_bytes = std::fs::read(&ledger).unwrap();

        let t = Tasks::open(&dir);
        // claude-seat is the claimant, NOT the owner, project lead, or integrator -> refused by name!
        let caller = Caller { principal_id: "p-c", name: Some("claude-seat"), project_id: None, session_id: None };
        let args: Vec<String> = ["task/902", "other-seat"].iter().map(|s| s.to_string()).collect();
        let say = handoff(&t, &args, &caller, &TestRoster).unwrap();
        let after_bytes = std::fs::read(&ledger).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(say.code, 2, "claimant who neither owns nor leads must be refused: {:?}", say.notes());
        let err = say.notes().join("\n");
        assert!(
            err.contains("only the row owner (walled-seat), project lead or integrator may hand task/902 off"),
            "must refuse by name: {err}"
        );
        assert_eq!(after_bytes, before_bytes, "refused handoff must leave ledger byte-identical");
    }
    #[test]
    fn a_bulk_handoff_of_union_only_rows_sends_the_new_owner_one_notice_naming_every_row() {
        let dir = std::env::temp_dir().join(format!("g5-legacy-handoff-bulk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let rows: String = ["task/903", "task/904", "task/905"]
            .iter()
            .map(|id| format!("{}\n", json!({"id": id, "status": "open", "title": format!("union-only {id}"), "owner": "walled-seat"})))
            .collect();
        std::fs::write(global.join("tasks.jsonl"), rows).unwrap();

        let t = Tasks::open(&dir);
        let caller = Caller { principal_id: "p-w", name: Some("walled-seat"), project_id: None, session_id: None };
        let args: Vec<String> = ["task/903", "task/904", "task/905", "claude-seat"].iter().map(|s| s.to_string()).collect();
        let say = handoff(&t, &args, &caller, &TestRoster).unwrap();
        let store = t.chat_store();
        let dm_text = std::fs::read_to_string(store.room_path(&fleetd_chat::store::dm_room("claude-seat"))).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(say.code, 0, "{:?} {:?}", say.lines(), say.notes());
        let acts: Vec<&str> = dm_text.lines().filter(|l| l.contains("[ACT]")).collect();
        assert_eq!(acts.len(), 1, "one notice for the whole call, never one per row: {dm_text}");
        assert!(acts[0].contains("@claude-seat [ACT] task/903, task/904, task/905 are yours now: walled-seat handed them to you"), "{dm_text}");
        assert_eq!(say.lines().iter().filter(|l| l.contains("is told in its inbox")).count(), 1, "{:?}", say.lines());
    }

    #[test]
    fn dead_seat_sweep_batches_seat_states_into_one_walk() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = std::env::temp_dir().join(format!("g5-dead-sweep-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut lines = String::new();
        for i in 0..6 {
            let row = json!({
                "id": format!("task/{}", 1000 + i),
                "kind": "task",
                "state": "open",
                "at": 1_700_000_000.0 + i as f64,
                "created": 1_700_000_000.0,
                "ev": "add",
                "by": "tester",
                "title": format!("open {i}"),
                "owner": format!("owner-{i}"),
            });
            lines.push_str(&row.to_string());
            lines.push('\n');
        }
        std::fs::write(dir.join("follow.jsonl"), lines).unwrap();

        let batch_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let single_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let bc = std::sync::Arc::clone(&batch_calls);
        let sc = std::sync::Arc::clone(&single_calls);
        let t = Tasks::open(&dir)
            .with_seat_state(std::sync::Arc::new(move |_| {
                sc.fetch_add(1, Ordering::SeqCst);
                Some("Working".into())
            }))
            .with_seat_states(std::sync::Arc::new(move |names: &[String]| {
                bc.fetch_add(1, Ordering::SeqCst);
                names.iter().map(|n| (n.clone(), Some("Working".into()))).collect()
            }));
        let report = dead_seat_sweep(&t, &TestRoster).expect("sweep runs");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(report.moved, 0);
        assert_eq!(batch_calls.load(Ordering::SeqCst), 1, "6 owners must be resolved in ONE batch census walk");
        assert_eq!(single_calls.load(Ordering::SeqCst), 0, "per-owner single seat_state must not be called when batch is bound");
    }

    /// A carried-over row (one that lives only in its own ledger of the routed union, never in the native record) held by
    /// a Gone seat goes to its project lead like a native row: written in its own ledger, no native copy, one notice to the
    /// lead. The same row held by a Gone seat whose rest stands stays put and says why; a live seat's row is never touched.
    #[test]
    fn dead_seat_sweep_hands_a_gone_seats_carried_over_rows_to_the_lead_and_leaves_a_rested_seats() {
        let dir = std::env::temp_dir().join(format!("dead-sweep-carried-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let project = dir.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.to_string_lossy().into_owned();
        std::fs::write(
            dir.join("registry.json"),
            serde_json::to_vec(&json!({"version": 1, "projects": {"proj": {"name": "proj", "path": path}}})).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("registry-authored.json"),
            serde_json::to_vec(&json!({"version": 1, "projects": {"proj": {"path": path, "team": {"v": 1, "members": [
                {"seat": "lead-seat", "family": "claude", "role": "lead"}]}}}}))
            .unwrap(),
        )
        .unwrap();
        let ledger = global.join("tasks.jsonl");
        let rows: String = [("task/901", "gone-seat"), ("task/902", "rested-seat"), ("task/903", "other-seat")]
            .iter()
            .map(|(id, owner)| {
                format!("{}\n", json!({"id": id, "status": "in_progress", "title": format!("carried {id}"), "owner": owner,
                                       "project": "proj", "refs": [format!("claimed:{owner}")]}))
            })
            .collect();
        std::fs::write(&ledger, rows).unwrap();
        let now = crate::clock::now();
        fleetd_seats::wake::rest::mark_with(&dir, "rested-seat", "rested-seat rests", "the-owner", "owner", None, now - 60.0, serde_json::Map::new())
            .expect("the rest writes");
        let states: BTreeMap<String, String> =
            [("gone-seat", "Gone"), ("rested-seat", "Gone"), ("other-seat", "Working"), ("lead-seat", "Listening")]
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
        let (one, batch) = (states.clone(), states);
        let t = Tasks::open(&dir)
            .with_seat_state(std::sync::Arc::new(move |seat: &str| one.get(seat).cloned()))
            .with_seat_states(std::sync::Arc::new(move |names: &[String]| {
                names.iter().map(|n| (n.clone(), batch.get(n).cloned())).collect()
            }));
        let st = Settings::load(&dir).unwrap();
        // A second sweep took the same snapshot before the first one moved the row.
        let snapshot = t.union_rows(&st).unwrap();
        let report = dead_seat_sweep(&t, &TestRoster).expect("sweep runs");
        let owners: BTreeMap<String, (String, Value)> = t
            .union_rows(&st)
            .unwrap()
            .rows
            .iter()
            .map(|(id, r)| (id.clone(), (s(r, "owner").to_owned(), r.get("refs").cloned().unwrap_or(Value::Null))))
            .collect();
        let follow = std::fs::read_to_string(dir.join("follow.jsonl")).unwrap_or_default();
        let store = t.chat_store();
        let dm_text = std::fs::read_to_string(store.room_path(&fleetd_chat::store::dm_room("lead-seat"))).unwrap_or_default();
        // Another writer reassigns it or changes its project before the stale sweep takes the ledger lock.
        for (owner, project) in [("other-seat", "proj"), ("gone-seat", "elsewhere")] {
            t.legacy_amend(&st, &ledger, "task/901", |prev| {
                let mut changed = legacy::derived(prev, crate::clock::now());
                changed.insert("owner".into(), json!(owner));
                changed.insert("project".into(), json!(project));
                changed.insert("refs".into(), json!([format!("claimed:{owner}")]));
                Ok(Some(changed))
            }).unwrap();
            let stale = legacy_handoff(&t, &st, &snapshot, "task/901", "lead-seat", SWEEP_BY, None, Authority::Sweep);
            let current = t.union_rows(&st).unwrap();
            let row = &current.rows["task/901"];
            assert_eq!(owner_of(row), owner, "a stale sweep must not take the row");
            assert_eq!(row["refs"], json!([format!("claimed:{owner}")]));
            assert!(stale.is_err(), "a changed sweep decision must be reported");
        }
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(report.moved, 1, "the Gone seat's carried-over row moves: {report:?}");
        assert_eq!(owners["task/901"].0, "lead-seat", "{owners:?}");
        assert_eq!(owners["task/901"].1, json!([]), "the dead holder's claim mark goes with it: {owners:?}");
        assert_eq!(owners["task/902"].0, "rested-seat", "a rested seat's rows stay put: {owners:?}");
        assert_eq!(owners["task/903"].0, "other-seat", "a live seat's row is never touched: {owners:?}");
        assert!(
            report.stayed.iter().any(|(id, why)| id == "task/902" && why.contains("rest")),
            "the rested seat's row says why it stays: {report:?}"
        );
        assert!(follow.trim().is_empty(), "no native copy is minted: {follow:?}");
        let acts: Vec<&str> = dm_text.lines().filter(|l| l.contains("[ACT]")).collect();
        assert_eq!(acts.len(), 1, "one notice to the lead: {dm_text}");
        assert!(acts[0].contains("@lead-seat [ACT]") && acts[0].contains("task/901") && acts[0].contains("gone-seat is Gone"), "{dm_text}");
    }

    #[test]
    fn handoff_with_split_front_chat_store_writes_addressed_dm_to_live_chat_not_global() {
        let dir = std::env::temp_dir().join(format!("g5-handoff-split-chat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_root = dir.join(fleetd_chat::store::FRONT_STATE_DIR);
        let live_chat = state_root.join("chat");
        std::fs::create_dir_all(&live_chat).unwrap();
        let now = crate::clock::now();
        let row = json!({
            "id": "task/950", "kind": "task", "state": "open", "title": "split chat",
            "owner": "walled-seat", "refs": [], "next": "do it", "due": now + 3600.0,
            "created": now - 60.0, "rev": 1, "ev": "add", "by": "walled-seat", "at": now - 30.0
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();

        let t = Tasks::open(&dir).with_custody_domain(&state_root, &live_chat);
        let caller = Caller { principal_id: "p-a", name: Some("walled-seat"), project_id: None, session_id: None };
        let args: Vec<String> = ["task/950", "claude-seat"].iter().map(|s| s.to_string()).collect();
        let say = handoff(&t, &args, &caller, &TestRoster).unwrap();
        let store = fleetd_chat::store::resolve_chat_store(&dir, None);
        let lane = fleetd_chat::store::dm_room("claude-seat");
        let rows = fleetd_chat::read::read_room_all(&store, &lane).unwrap_or_default();
        let stale_exists = dir.join("chat").join("dm").exists();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(say.code, 0, "{:?} {:?}", say.lines(), say.notes());
        assert!(!stale_exists, "must not write into stale <global>/chat/dm");
        assert_eq!(rows.len(), 1, "DM must land in canonical live chat store: {rows:?}");
        let text = rows[0].text.as_deref().unwrap_or_default();
        assert!(text.starts_with("@claude-seat [ACT] task/950 is yours now:"), "{text:?}");
    }

    // danger: secret: a seat hands itself a task whose write grant opens protected files, then claims it
    /// The other verbs that change who may move a row ask the same.
    #[test]
    fn only_who_may_move_a_row_with_a_write_grant_moves_it_and_every_other_row_stays_free() {
        let dir = std::env::temp_dir().join(format!("g5-handoff-grant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"judge.authorized_write_paths": [" task/960 =deploy/*.yml", "task/963=a", "task/965=b", "docs/*.md"]}).to_string()).unwrap();
        std::fs::write(dir.join("registry.json"), json!({"projects": {"elsewhere": {"path": "/nowhere"}}}).to_string()).unwrap();
        let now = crate::clock::now();
        let row = |id: &str, state: &str| json!({"id": id, "kind": "task", "state": state, "title": "t", "owner": "walled-seat", "refs": [], "next": "do it",
            "due": now + 3600.0, "created": now - 60.0, "rev": 1, "ev": "add", "by": "walled-seat", "at": now - 30.0});
        let rows = [("task/960", "open"), ("task/961", "open"), ("task/962", "open"), ("task/963", "done"), ("task/964", "done"), ("task/965", "open")];
        std::fs::write(dir.join("follow.jsonl"), rows.map(|(id, state)| format!("{}\n", row(id, state))).concat()).unwrap();
        let t = Tasks::open(&dir);
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        let caller = |by: &'static str| Caller { principal_id: "p", name: Some(by), project_id: None, session_id: None };
        let hand = |by: &'static str, w: &[&str]| handoff(&t, &words(w), &caller(by), &TestRoster).unwrap();
        let step = |w: &[&str]| crate::goals::step(&t, &words(w), Some("claude-seat"), &TestRoster);
        let project = |id: &str| crate::verbs::task(&t, "update", &words(&[id, "--project", "elsewhere", "--because", "it belongs there"]), &caller("claude-seat"), &TestRoster, None).unwrap();
        let owner = |id: &str| t.with_record(|r| { r.refresh()?; Ok(owner_of(r.get(id).unwrap()).to_owned()) }).unwrap();
        let refused = |what: &str, id: &str, say: &Say| {
            let said = say.notes().join("\n");
            assert!(say.code != 0 && said.contains("only its owner (walled-seat), its project's lead or the integrator") && said.contains(&format!("`fab task handoff {id} ")), "{what}: {said}");
            assert_eq!(owner(id), "walled-seat", "{what}");
        };

        refused("a stranger takes it", "task/960", &hand("claude-seat", &["task/960", "claude-seat"]));
        refused("a stranger gives it to a third seat", "task/960", &hand("claude-seat", &["task/960", "other-seat"]));
        refused("step --owner", "task/960", &step(&["task/960", "--owner", "claude-seat"]));
        refused("a move to another project, whose lead may then move it", "task/960", &project("task/960"));
        refused("a closed row opened again", "task/963", &step(&["task/963", "--act", "again", "--due", "2h"]));
        let batch = hand("claude-seat", &["task/960", "task/961", "claude-seat"]);
        refused("in a batch", "task/960", &batch);

        assert_eq!(owner("task/961"), "claude-seat", "a row with no grant is anybody's to take, in the same batch too: {:?}", batch.notes());
        for (what, say) in [
            ("step --owner", step(&["task/962", "--owner", "claude-seat"])),
            ("a move to another project", project("task/962")),
            ("a closed row opened again", step(&["task/964", "--act", "again", "--due", "2h"])),
            ("its owner hands a granted row on", hand("walled-seat", &["task/960", "claude-seat"])),
        ] {
            assert_eq!(say.code, 0, "{what}: {:?}", say.notes());
        }
        assert_eq!(owner("task/960"), "claude-seat");
        // As `hand_on` and the dead-seat sweep move one.
        let (st, seen) = (Settings::load(&dir).unwrap(), t.with_record(|r| Ok(r.get("task/965").unwrap().clone())).unwrap());
        move_native(&t, &st, &seen, "other-seat", SWEEP_BY, Authority::Sweep, "room".into(), now).expect("fleet's own movers ask nobody");
        assert_eq!(owner("task/965"), "other-seat");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hand_off_to_an_expert_moves_the_row_and_adds_one_note_and_the_mover_hands_it_none() {
        struct Everybody;
        impl Roster for Everybody {
            fn known(&self, _: &str) -> Option<bool> { Some(true) }
        }
        let dir = std::env::temp_dir().join(format!("g5-handoff-expert-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        std::fs::write(dir.join("seats/sage.json"), json!({"seat": "sage", "role": "expert"}).to_string()).unwrap();
        let now = crate::clock::now();
        let rows = ["task/1", "task/2"].map(|id| format!("{}\n", json!({"id": id, "kind": "task", "state": "open", "title": "t", "owner": "chief", "refs": [],
            "next": "do it", "due": now + 3600.0, "created": now - 60.0, "rev": 1, "ev": "add", "by": "chief", "at": now - 30.0})));
        std::fs::write(dir.join("follow.jsonl"), rows.concat()).unwrap();
        let t = Tasks::open(&dir).with_custody_domain(&dir, &dir.join("chat"));
        let hand = |by: &'static str, w: &[&str]| {
            let caller = Caller { principal_id: "p", name: Some(by), project_id: None, session_id: None };
            let say = handoff(&t, &w.iter().map(|s| s.to_string()).collect::<Vec<_>>(), &caller, &Everybody).unwrap();
            assert_eq!(say.code, 0, "{:?}", say.notes());
            say.lines().iter().filter(|l| l.starts_with("note:")).cloned().collect::<Vec<_>>()
        };

        let noted = hand("lead-seat", &["task/1", "task/2", "sage"]);
        assert_eq!(noted, ["note: sage is an expert. Are these rows in its area? If not, hand them to the expert of that area."]);
        assert_eq!(hand("lead-seat", &["task/1", "hand-a"]), Vec::<String>::new(), "a worker takes a row in silence");
        assert_eq!(hand("sage", &["task/1", "sage"]), Vec::<String>::new(), "an expert taking its own row is not asked");
        let seen = t.with_record(|r| Ok(r.get("task/1").unwrap().clone())).unwrap();
        let refused = hand_on(&t, &Everybody, None, &Value::Object(seen), "sage", "room").unwrap_err();
        assert!(refused.contains("sage is an expert"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
