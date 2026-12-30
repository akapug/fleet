//! A stop that ends an agent with work left owes its opener ONE row, kept until it is delivered.
//!
//! The row goes to whoever opened the seat ([`opener`]): the seat that started it, else the lead of its project, else the
//! paging order ([`crate::lead::candidates`]). A finished or quiet agent gives none ([`owed_stop`] files nothing when
//! nothing was under way), and a seat that comes back by itself takes its rows back ([`clear`]).

use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use super::SeatsDuty;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The owed rows, one file under the seats directory, keyed so one stop tells once. The name is `record_of`'s no-seat rule's
/// own (`fleetd_infra::seat_name::CUTS_FILE`), so the two never drift: this file is the owed file AND is no seat.
pub const FILE: &str = fleetd_infra::seat_name::CUTS_FILE;
/// What a row carries: to whom, what stopped it, which seat, and the words.
const KEYS: [&str; 4] = ["to", "by", "seat", "body"];

/// Where the owed rows stand: beside the seat records and the relaunch logs.
pub fn dir(state_root: &Path) -> PathBuf {
    state_root.join("seats")
}

fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// The owed rows in key order. An empty file, no file, or a file that is not an object reads as none: a row that does not
/// read owes nothing, and must not keep a stop from being said.
pub fn read(dir: &Path) -> Map<String, Value> {
    let Ok(bytes) = read_regular(&path(dir)) else { return Map::new() };
    serde_json::from_slice::<Value>(&bytes).ok().and_then(|doc| doc.as_object().cloned()).unwrap_or_default()
}

fn write(dir: &Path, rows: &Map<String, Value>) -> Result<(), String> {
    let _ = crate::home::create_private_dir(dir);
    let data = serde_json::to_vec_pretty(rows).map_err(|e| format!("the owed rows did not write ({e})"))?;
    replace_atomic(&path(dir), &data, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{} did not write ({e})", path(dir).display()))
}

/// File one owed row under `key`; a key already owed is not filed again, so one stop tells once however many passes meet
/// it. -> true when a row was filed.
pub fn file(dir: &Path, key: &str, cut: &Value) -> Result<bool, String> {
    if !KEYS.iter().all(|k| cut.get(*k).and_then(Value::as_str).is_some_and(|s| !s.is_empty())) {
        return Err(format!("an owed row is missing one of {KEYS:?}"));
    }
    let mut rows = read(dir);
    if rows.contains_key(key) { return Ok(false); }
    rows.insert(key.to_owned(), cut.clone());
    write(dir, &rows)?;
    Ok(true)
}

/// Take back the owed rows of `seat`: it came back by itself, or was opened again meanwhile, so nothing is owed about the
/// process that ended. A seat that reads as nothing but its name keeps its rows.
pub fn clear(dir: &Path, seat: &str) -> Result<(), String> {
    let mut rows = read(dir);
    let before = rows.len();
    rows.retain(|_, cut| cut.get("seat").and_then(Value::as_str) != Some(seat));
    if rows.len() == before { return Ok(()); }
    write(dir, &rows)
}

/// Send every owed row through `tell` and keep the ones the chat refused, for the next pass to try again. A row that went
/// is removed; a row whose seat is gone from the book is not sent again either. -> the bodies sent, in key order.
pub fn deliver(dir: &Path, records_dir: &Path, tell: Option<&fleetd_bones::bnw::Tell>) -> Result<Vec<String>, String> {
    let rows = read(dir);
    if rows.is_empty() { return Ok(Vec::new()); }
    let Some(tell) = tell else {
        // Nothing is bound to send with: the rows stand, and the seat's own log says why no one was told.
        for (key, cut) in &rows {
            let seat = cut["seat"].as_str().unwrap_or_default();
            crate::wake::relaunch::append_log(records_dir, seat, &format!("that row was not sent: no chat door is bound (owed row {key})"));
        }
        return Ok(Vec::new());
    };
    let mut delivered = Vec::new();
    let mut sent = BTreeMap::new();
    for (key, cut) in &rows {
        let (Some(to), Some(body), Some(seat)) = (cut["to"].as_str(), cut["body"].as_str(), cut["seat"].as_str()) else { continue };
        match tell(to, body, key) {
            Ok(()) => { delivered.push(key.clone()); sent.insert(key.clone(), body.to_owned()); }
            Err(why) => crate::wake::relaunch::append_log(records_dir, seat, &format!("that row was not sent: {why}")),
        }
    }
    if !delivered.is_empty() {
        let mut rows = read(dir);
        for key in &delivered { rows.remove(key); }
        write(dir, &rows)?;
    }
    Ok(sent.into_values().collect())
}

/// The lanes an open lane lease gives `seat`: the lease book `fab work claim` writes, read through the one reader
/// ([`fleetd_infra::claimsbook`]). A lease that has expired is not open; a book that does not read names no lane.
pub fn lanes(global: &Path, seat: &str, now: f64) -> Vec<String> {
    let Ok(book) = fleetd_infra::claimsbook::path(global) else { return Vec::new() };
    let Ok(bytes) = read_regular(&book) else { return Vec::new() };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else { return Vec::new() };
    let Some(rows) = doc.as_object() else { return Vec::new() };
    let mut out: Vec<String> = rows.iter()
        .filter(|(key, row)| key.starts_with("worktree:") && row.get("holder").and_then(Value::as_str) == Some(seat) && fleetd_infra::claimsbook::live(row, now))
        .filter_map(|(key, _)| key.rsplit(':').next().map(str::to_owned))
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn newcomer(global: &Path, chat: Option<&Path>, seat: &str, record: &Map<String, Value>, now: f64) -> Vec<String> {
    let lead = record.get("project").and_then(Value::as_str).and_then(|project| {
        let projects = crate::team::registered(global).ok()?;
        let (key, _) = crate::team::registered_as(&projects, project)?;
        let lead = crate::team::lead(global, key, &crate::team::home_policy(global).ok()?).ok()??;
        (!lead.eq_ignore_ascii_case(seat)).then(|| (key.clone(), lead))
    });
    let mut lines: Vec<String> = lead.iter().map(|(project, lead)| format!("Your lead on {project} is {lead}.")).collect();
    lines.push("Asks you owe: `fleet chat pending` shows them, the owed ones first.".to_owned());
    lines.push("The way in: commit in your lane's folder, then `fleet land enter` there.".to_owned());
    let open = lanes(global, seat, now);
    if !open.is_empty() { lines.push(format!("Your open lanes: {} (`fab work list`).", open.join(", "))); }
    let asked = lead.zip(chat).and_then(|((_, lead), chat)| {
        // Their standing room, where a lead briefs its agent.
        let rows = read_regular(&chat.join(format!("{}.jsonl", fleetd_infra::pair_room::room_for(&lead, seat)))).ok()?;
        let id = String::from_utf8_lossy(&rows).lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|row| row["from"].as_str() == Some(lead.as_str()) && row["text"].as_str().is_some_and(fleetd_infra::chat_lead::declared_act))
            .and_then(|row| row["id"].as_str().map(str::to_owned))?;
        Some(format!("{lead}'s newest [ACT] to you: `fleet chat read --id {id} --full`."))
    });
    lines.extend(asked);
    lines
}

/// Who a row about `seat` goes to: the seat that OPENED it (`opened_by`, written by every start and relaunch that proves
/// a caller name), else the lead of its project, else the paging order ([`crate::lead::candidates`]). Never the seat
/// itself, and never an unnamed caller.
pub fn opener(duty: &SeatsDuty, record: &Map<String, Value>, seat: &str) -> Option<String> {
    let settings = super::read_settings_map(&duty.global_dir).unwrap_or_default();
    let named = |who: Option<&str>| who.and_then(|w| {
        let w = w.trim();
        (crate::record::valid_name(w) && !w.eq_ignore_ascii_case("owner")).then(|| w.to_owned())
    });
    let first = |who: Vec<String>| who.into_iter().find(|w| !w.eq_ignore_ascii_case(seat));
    // The one who opened this seat, when its start proved a caller name: the criterion is the OPENER, and the lead is
    // only who is told when no record names one. A seat that opened itself is never told about itself.
    named(record.get(crate::record::OPENED_BY).and_then(Value::as_str))
        // An opener since removed reads no row, so the lead is told as when none is named.
        .filter(|who| !who.eq_ignore_ascii_case(seat) && super::start::seat_caller(duty, Some(who)).is_some())
        .or_else(|| record.get("project").and_then(Value::as_str).filter(|p| !p.is_empty())
            .and_then(|p| crate::standin::lead_now(&duty.global_dir, p, crate::record::now_epoch()).ok().flatten())
            .and_then(|l| named(Some(&l))))
        .or_else(|| first(duty.lead_candidates(record, &|key| settings.get(key).cloned())))
}

/// What a stop of `seat` left under way: the helpers its end CUT, the open lanes it holds, and what still runs beside it.
/// A helper that ended by itself before the end is not work left. Empty when the agent was finished or quiet, which owes
/// no row.
pub fn left_under(duty: &SeatsDuty, seat: &str, left: &[String], now: f64) -> Vec<String> {
    let mut what: Vec<String> = Vec::new();
    if let Some(door) = crate::helperdoor::read(&dir(&duty.state_root), seat) {
        what.extend(door.helpers.iter()
            .filter(|h| h.fate == crate::helperdoor::Fate::Cut || h.fate == crate::helperdoor::Fate::Lost || h.fate == crate::helperdoor::Fate::Unread)
            .map(|h| format!("{} ({})", h.what, h.id)));
        what.extend(door.unread.iter().cloned());
    }
    what.extend(lanes(&duty.global_dir, seat, now).into_iter().map(|lane| format!("its open lane {lane}")));
    for said in left {
        if !what.contains(said) { what.push(said.clone()); }
    }
    what
}

/// One stop of `seat` that ended it with work left: file the one row its opener is owed.
#[allow(clippy::too_many_arguments)]
pub fn owed_stop(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, verb: &str, by: &str, left: &[String], wake: &str, sweep: bool) {
    if duty.seat_tell.is_none() { return; }
    if sweep { return; }
    let now = crate::record::now_epoch();
    let what = left_under(duty, seat, left, now);
    if what.is_empty() { return; }
    let records_dir = dir(&duty.state_root);
    let key = format!("seat-stop-{seat}-{}", now as i64);
    let Some(who) = opener(duty, record, seat) else {
        crate::wake::relaunch::append_log(&records_dir, seat, &format!("fleet seat {verb}: {seat} was stopped with work left, and that row was not sent: it names nobody who opened it"));
        return;
    };
    // A stop by the owner's own press tells nobody who stopped it, but does tell what was open.
    let by_word = if super::relaunch::is_the_owner(duty, by) { String::new() } else { format!(" (stopped by {by})") };
    let body = format!("[ACT] @{who} {seat} was stopped{by_word} by a {verb} with work left: {}. Wake it: `{wake}`", what.join("; "));
    if let Err(why) = file(&records_dir, &key, &json!({"to": who, "by": by, "seat": seat, "body": body})) {
        crate::wake::relaunch::append_log(&records_dir, seat, &format!("fleet seat {verb}: {seat} was stopped with work left, and that row was not filed ({why})"));
        return;
    }
    match deliver(&records_dir, &records_dir, duty.seat_tell.as_ref()) {
        Ok(_) => {}
        Err(why) => crate::wake::relaunch::append_log(&records_dir, seat, &format!("fleet seat {verb}: {seat}: the row owed to its opener was not sent ({why}); it is kept and tried again")),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_named_by_both_its_caller_and_the_door_stands_once() {
        let root = std::env::temp_dir().join(format!("cuts-dedup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state/seats")).unwrap();
        std::fs::create_dir_all(root.join("global")).unwrap();
        let duty = SeatsDuty::new(&root.join("global"), &root.join("state"), None);
        // The door names a Cut helper h1 and a distinct Lost helper h2. dir(state_root) is state_root/seats, so the
        // door stands there and left_under reads it. Only h2 proves the door was read — h1 also stands in the caller's
        // own list, so it would appear even if the door did not read; h2 is named once beside it.
        let door = json!({
            "seat": "s", "session": "sid", "by": "x", "phase": "cut",
            "asked_at": 0.0, "until": 0.0, "since": 0.0,
            "helpers": [
                {"id": "h1", "what": "check the queue", "kind": "subagent", "model": "m", "brief": "b", "fate": "cut"},
                {"id": "h2", "what": "the other", "kind": "subagent", "model": "m", "brief": "b", "fate": "lost"}
            ]
        });
        std::fs::write(dir(&root.join("state")).join(format!("s{}", crate::helperdoor::FILE)), door.to_string()).unwrap();
        // The caller's own end cut the same helper h1 and names it.
        let left = vec!["check the queue (h1)".to_owned()];
        let what = left_under(&duty, "s", &left, crate::record::now_epoch());
        // The door was read: its distinct helper h2 stands beside the one named by both.
        assert!(what.iter().any(|w| w == "the other (h2)"), "the door was read, its helper stands: {what:?}");
        // The helper named by both its caller and the door stands once, never twice.
        let n = what.iter().filter(|w| *w == "check the queue (h1)").count();
        assert_eq!(n, 1, "the helper named by both stands once: {what:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cut_owed_written_is_not_a_seat_in_the_list() {
        let root = std::env::temp_dir().join(format!("demokb-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let seats = root.join("seats");
        std::fs::create_dir_all(&seats).unwrap();
        std::fs::write(seats.join("me.json"), "{}").unwrap();
        // The owed file is written beside the seat records.
        let cut = json!({"to": "lead", "by": "lead", "seat": "s", "body": "[ACT] @lead s was stopped"});
        file(&seats, "seat-stop-s-1", &cut).unwrap();
        // The keep: a file already written is still found once, by the owed machinery's own read.
        assert!(read(&seats).contains_key("seat-stop-s-1"), "the owed row is still found: {:?}", read(&seats));
        // The criterion: the list of seats holds no demokb, and the real seat is still listed.
        let names = crate::record::read_dir_names(&seats).unwrap();
        assert!(!names.iter().any(|n| n == "demokb"), "the list of seats holds demokb: {names:?}");
        assert!(names.iter().any(|n| n == "me"), "the real seat is still listed: {names:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
