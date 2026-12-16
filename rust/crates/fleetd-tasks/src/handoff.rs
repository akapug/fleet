//! `fab task handoff ID [ID...] SEAT` (gen3 fleetd/ownerops.py -> follow.py `cmd_task`'s handoff arm,
//! `Follow.handoff`, `Follow.handoff_many`, `_handoff_task_many`): give one row, or a whole family, to a seat.
//!
//! The record is written FIRST, then the seat is told in its inbox by DM (gen3: "a handoff that wrote and told nobody was
//! naive r6's task 11"). The row moves `owner` to the seat, its `ev` is `handoff`, its `rev` rises; the sender of the DM is
//! the machine subsystem `goal-steps`. A row the seat already holds is Unchanged: no write, no second DM.
//!
//! Native handoffs revise the owner under the custody fence, then the record CAS. Returning a forced claim can move
//! custody even when the nominal owner never changed. Notices run after both locks have been released.
//!
//! Two rules the oracle states and this keeps:
//! * a batch ("more than one id") refuses WHOLE with `voluntary owner handoff accepts exactly one task revision per act`
//!   when any named row's current owner is the actor — a batch does not quietly keep the id the actor already holds
//!   (`handoff_many`); and
//! * a batch sends ONE notice to the new owner (naming every row it took) and ONE to each previous holder (naming every
//!   row it gave up), never one DM per row.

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

/// gen3 taskverbs._may_move (e6cc6844f12b): whether `by` may move a row's clock or hand off a union-only row — the
/// current row owner, the configured integrator seat, or the row's authored project lead.
pub(crate) fn may_move(root: &Path, st: &Settings, row: &Row, by: &str) -> bool {
    let me = by.to_lowercase();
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

/// gen3 follow.SENDER for the handoff notice: the machine subsystem the inbox row is posted under.
const SENDER: &str = "goal-steps";

/// The seat verdicts (`fleet seat state`'s word) of a seat that takes no handed work: resting (an owner rest, or a derived
/// one such as its pool's hard reserve), cut off by its account, parked, retired or archived (gen3 fleetd/follow.py
/// UNTAKEN_STATES, c03dd95755). 12-05 16:34Z: task/13279 was handed to fleet-rebuild-glm, RESTING on the zai hard reserve,
/// which spent a parked pool's turn to decline it.
pub const UNTAKEN_STATES: [&str; 5] = ["Paused", "Cut off", "Parked", "Retired", "Archived"];

/// The seat verdicts the daily sweep hands a row off from (ledger follow-on item (2), owner 12-12): a seat that reads Gone
/// is not registered any more (`fleet seat state` says nothing to resume it), and one that reads Archived will never act on
/// a row it holds, so its rows sit stale forever. Both are also named among UNTAKEN_STATES (12-05 16:34Z), so the lead a
/// row is handed to is read first and a resting lead is left holding the row rather than handed one.
pub const DEAD_SEAT_STATES: [&str; 2] = ["Gone", "Archived"];

/// The sweep's author in the record (`may_move` lets the author lead every row); no notice is sent to it.
const SWEEP_BY: &str = "fleetd";
/// The notice's author the sweep's bulk handoff posts in its own name.
const SWEEP_NOTICED_BY: &str = "the daily sweep";

/// Why a handoff may not give a row to `to`, or None (gen3 `Follow._recipient_refusal`): its seat verdict is one of
/// UNTAKEN_STATES. Unowned, an unbound reader or a verdict that did not read never refuses: only a verdict that was read
/// may stop a handoff.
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

/// `fab task handoff ID [ID...] SEAT [--because TEXT]` over the native record. The `by` seat is the proved caller's name;
/// every write refuses without one (author UNKNOWN), as gen3's ownerops does before it reads the record.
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
    // handoff reads only --because (gen3 TASK_LEG_FLAGS["handoff"]); any other leg's flag is refused rather than ignored.
    let mut foreign: Vec<&String> = fields.keys().filter(|k| k.as_str() != "because").collect();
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
            let rid = match crate::verbs::resolve_task_id(token, record) {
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
    // The recipient's verdict refuses every id before any write or DM (gen3 c03dd95755).
    if let Some(why) = &refused {
        let mut say = say;
        for rid in &rids {
            say.err(&format!("fab task handoff: {rid} did NOT move to {to}: {why}"));
        }
        say.code = 1;
        return Ok(say);
    }
    // ONE OWNER READ PER ID (gen3 e6cc6844f12b): any id not held by a live native record routes via legacy::pick to its
    // own union ledger instead of refusing "no follow-through record". Union lock is taken with the record lock free.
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
        let mut say = say;
        return Ok(match legacy_handoff(t, &st, rows, rid, &to, by, because) {
            Ok(LegacyMoved::Unchanged(line)) => {
                say.out(&line);
                say
            }
            Ok(LegacyMoved::Moved { status, title }) => {
                say.out(&format!("{rid} handoff [{status}]"));
                say.out(&format!("  {}", tell_new_owner(t.root(), &st, &to, by, because, &[rid.as_str()], &format!("{rid} ({title})"))));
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
            let mut say = say;
            match move_native(t, &st, rec, &to, by, notice.of(rid, &to), crate::clock::now()) {
                Ok(Some(row)) => {
                    say.out(&format!("{} {} [{}]", s(&row, "id"), s(&row, "ev"), s(&row, "state")));
                    say.out(&format!("  {}", tell(t.root(), &st, &row, by, because)));
                }
                Ok(None) => say.out(&verbs::said(&format!("fab task handoff {rid}"), &format!("{to}'s"))),
                Err(why) => return Ok(say.fail(2, &format!("fab task handoff: {why}"))),
            }
            return Ok(say);
        }
        return many(t, &st, &rids, &to, by, &notice).map(|(say, _)| say);
    }
    let rows = union_rows.as_ref().expect("union read for legacy ids");
    let mut say = say;
    // ONE NOTICE PER RECIPIENT (owner 12-12 05:35Z, ledger proposal point 5): a batch that spans both ledgers tells the
    // new owner once, naming every row it took, never one DM per legacy row (12-12: 40 handoffs, 40 DMs).
    let mut moved_legacy: Vec<(String, String)> = Vec::new();
    let mut err_ids: Vec<String> = Vec::new();
    for rid in &legacy_ids {
        match legacy_handoff(t, &st, rows, rid, &to, by, because) {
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
        let (nat, moved) = many(t, &st, &native_ids, &to, by, &notice)?;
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
        say.out(&format!("  {}", tell_new_owner(t.root(), &st, &to, by, because, &ids, &listed)));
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

/// gen3 taskverbs.legacy_handoff (e6cc6844f12b): hand off a union-only row IN ITS OWN LEDGER under that ledger's lock,
/// dropping `claimed:` marks, enforcing `may_move` (owner, project lead, integrator), and minting no native shadow in
/// follow.jsonl. The caller tells the new owner, once per call however many rows moved (`tell_new_owner`).
fn legacy_handoff(
    t: &Tasks,
    st: &Settings,
    rows: &crate::union::Rows,
    rid: &str,
    to: &str,
    by: &str,
    because: Option<&str>,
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
    let wrote = t.legacy_amend(st, &ledger, &held, |prev| {
        if !legacy::open(prev) {
            return Err(format!("{rid} is {}; nothing to hand off", s(prev, "status")));
        }
        let old = s(prev, "owner").trim().to_owned();
        if old.eq_ignore_ascii_case(to) {
            unchanged = true;
            return Ok(None);
        }
        if !may_move(t.root(), st, prev, by) {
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
        new.insert("refs".into(), Value::Array(refs));
        new.insert("comments".into(), Value::Array(comments));
        out_status = s(&new, "status").to_owned();
        out_title = s(&new, "title").to_owned();
        Ok(Some(new))
    })?;
    if unchanged || !wrote {
        return Ok(LegacyMoved::Unchanged(verbs::said(
            &format!("fab task handoff {rid}"),
            &format!("{to}'s"),
        )));
    }
    Ok(LegacyMoved::Moved { status: out_status, title: out_title })
}

/// The one `[ACT]` notice a handoff call sends its new owner, naming every row it took (`listed`), and the line the caller
/// prints about it; nobody is told when the actor hands rows to itself.
fn tell_new_owner(root: &Path, st: &Settings, to: &str, by: &str, because: Option<&str>, ids: &[&str], listed: &str) -> String {
    if to.eq_ignore_ascii_case(by) {
        return "you hold it yourself, so nobody is told".to_owned();
    }
    let because = because.map(|b| b.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|b| !b.is_empty());
    post_with(root, st, to, &act_text(ids, by, because.as_deref(), listed))
}

fn post_with(root: &Path, st: &Settings, owner: &str, text: &str) -> String {
    let store = fleetd_chat::ChatStore::new(root.join(&st.chat_dir), root);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
    let room = fleetd_chat::store::dm_room(owner);
    match fleetd_chat::post::machine_row(&store, &room, SENDER, text, seed.as_ref(), None) {
        Ok(row) => format!(
            "{owner} is told in its inbox (`fleet chat read --dm`), DM {}",
            row.id.unwrap_or_default()
        ),
        Err(why) => format!("{owner} is NOT told: the DM did not leave (ChatError: {why}); tell it yourself"),
    }
}

/// The seat a handoff names: a live roster seat, or the word unowned (gen3 `_owner_error`).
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
fn move_native(
    t: &Tasks,
    st: &Settings,
    rec: &Row,
    to: &str,
    by: &str,
    note: String,
    now: f64,
) -> Result<Option<Row>, String> {
    let rid = s(rec, "id");
    if closed(rec) {
        return Err(format!("{rid} is {} — add it again to reopen", s(rec, "state")));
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
        invariants(rec)?;
        // gen3 `_revised`: the state stays put, `told`/`led`/`paged` clear, `rev` rises, `touched` moves.
        let rev = rec.get("rev").and_then(Value::as_u64).unwrap_or(1);
        for (k, v) in [
            ("owner", Value::from(to)),
            ("touched", Value::from(now)),
            ("told", Value::Null),
            ("led", Value::Null),
            ("paged", Value::Null),
            ("rev", Value::from(rev + 1)),
        ] {
            new.insert(k.into(), v);
        }
        verbs::stamp(&mut new, "handoff", by, Value::from(note), now);
        let row = t.with_record(|record| record.locked(|r| r.publish(new, Expect::Row(rec))))?;
        Ok((Some(row), true))
    })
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
    /// gen3 `because or "handed to %s"`, per row: the row's own reason where the caller named one.
    fn of(&self, id: &str, to: &str) -> String {
        self.why
            .get(id)
            .cloned()
            .or_else(|| self.because.map(str::to_owned))
            .unwrap_or_else(|| format!("handed to {to}"))
    }
}

/// gen3 Follow.handoff_many, the batch arm: every row in `rids` moves under one write pass; one notice to the new owner
/// naming every row it took, one to each previous holder naming every row it gave up. Any failure is REPORTED per id,
/// never silent. The batch refuses whole when any named row is already the actor's (gen3's one-revision-per-act rule).
fn many(t: &Tasks, st: &Settings, rids: &[String], to: &str, by: &str, notice: &Notice<'_>) -> Result<(Say, Vec<Row>), String> {
    let mut say = Say::default();
    // Release the snapshot lock before taking custody for any row.
    let rows = t.with_record(|record| {
        record.refresh()?;
        Ok(rids.iter().map(|rid| record.get(rid).cloned()).collect::<Vec<_>>())
    })?;
    // gen3 handoff_many: a task row the actor owns in a batch refuses the whole act (not just that id).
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
        match move_native(t, st, &rec, to, by, notice.of(rid, to), now) {
            Ok(None) => errs.push((rid.clone(), format!("{to}'s already"))),
            Ok(Some(row)) => {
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
        say.out(&format!("  {}", post_with(t.root(), st, to, &text)));
    }
    // ONE notice per previous holder, naming every row it gave up.
    for (owner, rows) in &prev {
        let ids: Vec<&str> = rows.iter().map(|r| s(r, "id")).collect();
        let listed: Vec<String> = rows.iter().map(|r| listing_for(r, notice.why)).collect();
        let text = fyi_text(&ids, to, notice.because, &listed.join("; "));
        say.out(&format!("  {}", post_with(t.root(), st, owner, &text)));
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

/// gen3 `_iso`/label: the `[ACT]` line a new owner reads, naming the row's next step and its due.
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

/// gen3 `[FYI]` line a previous holder reads: the rows it no longer owns, each with the reason the call names for it.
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

/// The `ID (next step; due STAMP)` list a notice names, one per row (gen3's join of `"%s (%s)" % (id, label(row))`).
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

/// gen3's one-row phrase inside a notice: the next act (or its label) and its due, or its recheck cadence.
fn sentence(row: &Row) -> String {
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

/// A row's `due` as the stamp gen3 writes (`_iso`): an ISO string passes through, a number is formatted.
fn clock_due(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_f64().map(crate::clock::iso).unwrap_or_default(),
        _ => String::new(),
    }
}

/// The row invariants gen3 `_revised` enforces before any move, read here because a handoff is a revise of just the owner:
/// a clock (a due or a recheck) so open work never goes stale silently, a next act on a task, and a check that names its
/// recheck. Err is the refusal `_revised` would give, naming the row.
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

/// gen3 Follow.handoff's one DM to the new owner, and the line the caller prints about it: whether the DM left, and its
/// id when it did. The record is already written; a DM that did not leave says so, and never unwrites the move.
fn tell(root: &Path, st: &Settings, row: &Row, by: &str, because: Option<&str>) -> String {
    let rid = s(row, "id");
    if s(row, "owner") == by {
        return "you hold it yourself, so nobody is told".to_owned();
    }
    let text = format!(
        "[ACT] {rid} is yours now: {by} handed it to you{}. {}.",
        because.map(|b| format!(" ({b})")).unwrap_or_default(),
        sentence(row)
    );
    post_with(root, st, s(row, "owner"), &text)
}

// ---- the daily dead-seat sweep ---------------------------------------------------------------------------------------

/// What one sweep pass did: the rows it moved and why each other row stayed (a dead seat's project lead is dead,
/// unresolvable or not on the roster), what the handoff said about them, and what the pass could not do (a lead not on
/// the roster, a resting lead, and what the writes refused).
#[derive(Debug, Default)]
pub struct SweepReport {
    pub moved: usize,
    /// Each row that stayed, with the reason its lead was not taken: a dead, unread or unresolvable lead, or the
    /// handoff door's refusal (a resting lead, a roster that did not read).
    pub stayed: Vec<(String, String)>,
    /// What the handoff's notice said (its [ACT] line and the line about the DM that left), and what it could not do.
    pub said: Vec<String>,
    pub why: Vec<String>,
}

/// LEDGER FOLLOW-ON ITEM (2): the daily sweep of rows a dead seat holds. Every open row whose owner reads Gone or
/// Archived (DEAD_SEAT_STATES) is handed to that row's project lead (the lead `may_move` resolves) through the bulk
/// handoff `many`, ONE notice per recipient, and the notice names the reason for every row: the seat it leaves and the
/// verdict that seat reads. The land meter's pass (fleetd-gates land/lander/meter.rs `dead_seat_sweep`) runs this through
/// duty 8's task door on duty 5's clock, with no land bound.
///
/// The row stays where no lead can be resolved (no `about`/`project` tag, no registry entry, no authored lead): a
/// guessed recipient is worse than a stale row. A lead that reads Gone/Archived, no verdict or is not on the roster is
/// left holding nothing new (`recipient_refusal`, `resolve_owner`). The record is read once and written per recipient
/// under its lock; a row whose write is refused stays and is reported, never retried within the pass.
pub fn dead_seat_sweep(t: &Tasks, roster: &dyn Roster) -> Result<SweepReport, String> {
    let st = Settings::load(t.root())?;
    // One read of the record's open rows (each its id, owner and project tag). The record answers its rows newest first;
    // the sweep sorts them by id, so a lead is told of its rows in id order.
    let mut open = t.with_record(|record| {
        record.refresh()?;
        Ok(record
            .records()
            .filter(|r| !closed(r) && !owner_of(r).is_empty())
            .map(|r| (s(r, "id").to_owned(), owner_of(r).to_owned(), verbs::tagged_project(r).unwrap_or_default().to_owned()))
            .collect::<Vec<(String, String, String)>>())
    })?;
    open.sort_by(|a, b| a.0.cmp(&b.0));
    // Every seat verdict the sweep reads is the task door's own (`Tasks::seat_state`, the word `fleet seat state` reads):
    // the owners' here, each lead's below, one read per seat, never under the record's lock.
    let owners: Vec<String> = open.iter().map(|(_, owner, _)| owner.clone()).collect();
    let seats = seat_states(t, owners);
    let mut report = SweepReport::default();
    // Each project's lead is read once (the authored team is a read per project), as is each lead's verdict.
    let mut leads: BTreeMap<String, Result<String, String>> = BTreeMap::new();
    let mut lead_verdicts: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut recipients: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    // Resolve candidate project leads first so any lead verdicts not already in `seats` are read in ONE batch walk.
    struct SweepRow<'a> {
        id: &'a str,
        owner: &'a str,
        project: &'a str,
        state: &'a str,
        lead: Result<String, String>,
    }
    let mut resolved_rows: Vec<SweepRow<'_>> = Vec::new();
    let mut missing_leads: BTreeSet<String> = BTreeSet::new();
    for (id, owner, project) in &open {
        let Some(Some(state)) = seats.get(owner) else {
            continue; // the owner's verdict did not read: UNKNOWN, never dead
        };
        if !dead(state) {
            continue;
        }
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
            state: state.as_str(),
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
                report.stayed.push((id.to_owned(), format!("its project {project} lead is {owner} itself, which reads {state}")));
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
            Some(_) => recipients
                .entry(lead.clone())
                .or_default()
                .push((id.to_owned(), format!("its owner {owner} is {state}; {lead} is its project lead"))),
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
        let ids: Vec<String> = rows.iter().map(|(id, _)| id.clone()).collect();
        let reasons: BTreeMap<String, String> = rows.into_iter().collect();
        // The sweep sends its own single [ACT] notice after the batch, naming only the rows that moved.
        let notice = Notice { because: None, why: &reasons, act: false };
        let (say, moved) = many(t, &st, &ids, &to, SWEEP_BY, &notice)?;
        report.moved += moved.len();
        report.said.extend(say.lines().iter().cloned());
        report.why.extend(say.notes().iter().cloned());
        if !moved.is_empty() {
            let ids: Vec<&str> = moved.iter().map(|r| s(r, "id")).collect();
            let listed: Vec<String> = moved.iter().map(|r| listing_for(r, &reasons)).collect();
            let text = act_text(&ids, SWEEP_NOTICED_BY, None, &listed.join("; "));
            report.said.push(post_with(t.root(), &st, &to, &text));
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

        // 3. New owner received the [ACT] DM in its inbox.
        let st = Settings::load(&dir).unwrap();
        let store = fleetd_chat::ChatStore::new(dir.join(&st.chat_dir), &dir);
        let dm_path = store.room_path(&fleetd_chat::store::dm_room("claude-seat"));
        let dm_text = std::fs::read_to_string(&dm_path).expect("DM written to claude-seat inbox");
        assert!(dm_text.contains("[ACT] demo/101 is yours now: walled-seat handed it to you (walled)"), "{dm_text}");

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
    /// ONE NOTICE PER RECIPIENT (owner 12-12 05:35Z, ledger proposal point 5): a call that hands several union-only rows to
    /// one seat tells it once, naming every row, never one DM per row (12-12: 40 handoffs sent 40 DMs).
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
        let st = Settings::load(&dir).unwrap();
        let store = fleetd_chat::ChatStore::new(dir.join(&st.chat_dir), &dir);
        let dm_text = std::fs::read_to_string(store.room_path(&fleetd_chat::store::dm_room("claude-seat"))).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(say.code, 0, "{:?} {:?}", say.lines(), say.notes());
        let acts: Vec<&str> = dm_text.lines().filter(|l| l.contains("[ACT]")).collect();
        assert_eq!(acts.len(), 1, "one notice for the whole call, never one per row: {dm_text}");
        assert!(acts[0].contains("task/903, task/904, task/905 are yours now: walled-seat handed them to you"), "{dm_text}");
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
}
