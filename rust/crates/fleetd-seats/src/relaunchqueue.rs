//! `fleet seat relaunch <seat>` at the seat's turn end: the queued relaunch (owner 12-01: "make a queued relaunch fire at the
//! seat's next turn boundary ... stays queued and visible until it fires, never gives up; --now stays the explicit
//! interrupt").
//!
//! THE CLASS (12-09 18:43Z, front 1e6176574). Seven live Claude seats had to be relaunched to load a plugin
//! (CLAUDE_CODE_PLUGIN_DIRS is read only at claude start), and the only relaunches were `--now` (interrupts the turn) and
//! `--no-drain` (closes the pane): a plain relaunch of a running seat answered "this front carries no drain queue".
//!
//! THE QUEUE IS CLAUDE CODE'S OWN. A slash command typed into a busy Claude Code pane waits for the turn to end (owner,
//! 12-09). So a relaunch without `--now` types the family's exit text (`seats.relaunch_now_exit_text`, `/exit`) into the
//! seat's pane by PID custody (crate::relaunchstop::custody_pane), through the one gated pane typer (the hold gate and the
//! notice-and-stash box, `seats.box_grace_s`, when a person is typing), with no Escape before it, and writes this queued
//! record. Nothing else waits in the request.
//!
//! THE FIRE is the seat waker's look (crate::waketick, every `bones.seat_wake.look_s`), [`step`] per record:
//! * the queued process still runs and its pane shows Claude Code's exit dialog (`seats.relaunch_now_dialog`, "Exit and
//!   stop tasks", shown when background work runs, which the seat's own waiter always is): the dialog is confirmed with
//!   Enter only when no background work of its own is live ([`live_work`]); while some is, or its reading is UNKNOWN, the
//!   dialog stays up and the record says why, so a relaunch never ends an agent or a shell mid-flight. `--force` confirms;
//! * every queued process has ended and the seat runs nothing: the seat is started again by the relaunch verb itself (its
//!   rest, proxy and placement refusals asked again), the same start `--now` makes; a refusal keeps the record and says why;
//! * every queued process has ended and the seat runs another one: another hand started it, so the record is dropped;
//! * an unread census or register: nothing is decided, the record stays.
//!
//! No record expires: it stays in `fleet seat status` until it fires, and asking again re-types the exit and replaces it.
//!
//! A VENDOR CLI'S QUEUE TYPES NOTHING INTO ITS TURN (12-12 04:18Z, local-ai 57180bf7: a plain relaunch of the pi seat
//! fleet-rebuild-qwen refused, since only Claude Code is measured to hold a typed exit to its turn end). Its record carries
//! [`TURN_END`]: nothing was typed, and the waker's look relaunches it once its turn reads between turns, which types its
//! family's exit (`Family::exit_text`, pi's `/quit`) or closes its pane when its family names none, and starts it only once
//! every queued pid has ended ([`crate::relaunchstop::stop_first`]). Past `seats.relaunch_drain_s` from [`QUEUED_AT`]
//! (gen3's drain bound) it says so once, naming the pid that still runs, and STAYS QUEUED like every other record (12-12
//! 14:13Z: fe72f3af4f's give-up removed fleet-rebuild-qwen's record while pi pid 4017808 ran on, so `fleet seat status`
//! showed no queue and readers took the relaunch for done; its turn then ended at 14:15:24Z and sat between turns 9 minutes
//! with no queue left to fire).
//!
//! BACKGROUND WORK REFUSES THE QUEUE TOO (owner 12-09: `/exit` ends in-process background agents). Before the exit is
//! typed, [`live_work`] reads the pane's agent rows (`seats.relaunch_agent_row_marks`: Claude Code lists each live
//! background agent under its footer, "◯ builder  Polling ... 2h 38m") and the session transcript's own story of each
//! background call (crate::foldswitch::running_background, gen3 `running_background`, which never counts the seat's own
//! `fleet chat wait` waiter or a Monitor). The footer's shell count is NOT read: it counts the waiter every seat runs.

use crate::foldswitch::{running_background_of, Censuses};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The queued record's file under the seat records directory: `<seat>.relaunch.queued`.
pub const QUEUED: &str = ".relaunch.queued";
/// The pane-row marks of a live background agent (settings words).
pub const AGENT_MARKS: &str = "seats.relaunch_agent_row_marks";
/// A vendor CLI's queue: nothing was typed, and it waits for the seat's turn to end (true when so).
pub const TURN_END: &str = "turn_end";
/// When a [`TURN_END`] queue was first asked (epoch seconds): its `seats.relaunch_drain_s` runs from here, past which its
/// status names the pid that outlived the bound.
pub const QUEUED_AT: &str = "queued_at";

pub fn path(records_dir: &Path, seat: &str) -> PathBuf {
    records_dir.join(format!("{seat}{QUEUED}"))
}

fn checked_path(records_dir: &Path, seat: &str) -> Result<PathBuf, String> {
    if crate::record::valid_name(seat) && !matches!(seat, "." | "..") {
        Ok(path(records_dir, seat))
    } else {
        Err(format!("{seat:?} is not a valid seat name"))
    }
}

/// The seat's queued relaunch, or None (absent, unreadable, or naming another seat).
pub fn read(records_dir: &Path, seat: &str) -> Option<Map<String, Value>> {
    let p = checked_path(records_dir, seat).ok()?;
    let bytes = fleetd_infra::fs::read_regular(&p).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?.as_object().filter(|d| d.get("seat").and_then(Value::as_str) == Some(seat)).cloned()
}

pub fn write(records_dir: &Path, seat: &str, doc: &Map<String, Value>) -> Result<(), String> {
    let p = checked_path(records_dir, seat)?;
    let _ = crate::home::create_private_dir(records_dir);
    crate::wake::write_atomic_json(&p, &Value::Object(doc.clone()))
}

pub fn remove(records_dir: &Path, seat: &str) {
    if let Ok(p) = checked_path(records_dir, seat) {
        let _ = std::fs::remove_file(p);
    }
}

/// Every seat with a queued relaunch, sorted.
pub fn queued_seats(records_dir: &Path) -> Vec<String> {
    let Ok(it) = std::fs::read_dir(records_dir) else { return Vec::new() };
    let mut seats: Vec<String> = it.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(QUEUED).map(str::to_owned)).collect();
    seats.sort();
    seats
}

/// The record a queue writes: who asked, the pane and the processes its exit went to, and the verb's own words (the fire
/// runs them again once the process is gone).
#[allow(clippy::too_many_arguments)]
pub fn record(seat: &str, args: &[String], by: &str, at: &str, handle: &str, exit: &str, pids: &BTreeMap<i32, Option<u64>>, forced: bool) -> Map<String, Value> {
    let pids: Vec<Value> = pids.iter().map(|(p, born)| json!([p, born])).collect();
    json!({"seat": seat, "args": args, "by": by, "at": at, "handle": handle, "exit": exit, "pids": pids, "forced": forced})
        .as_object().cloned().unwrap_or_default()
}

/// The queued processes, as written.
pub fn pids(doc: &Map<String, Value>) -> Vec<(i32, Option<u64>)> {
    doc.get("pids").and_then(Value::as_array).into_iter().flatten().filter_map(|p| {
        let p = p.as_array()?;
        Some((i32::try_from(p.first()?.as_i64()?).ok()?, p.get(1).and_then(Value::as_u64)))
    }).collect()
}

/// What `fleet seat status` says of a queued relaunch.
pub fn phrase(doc: &Map<String, Value>) -> String {
    let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("?");
    let mut said = if doc.get(TURN_END).and_then(Value::as_bool) == Some(true) {
        let ends = match text("exit") { "" | "?" => "its pane's process is ended".to_owned(), exit => format!("{exit} is typed") };
        let pids = pids(doc).iter().map(|(p, _)| p.to_string()).collect::<Vec<_>>().join(", ");
        format!("queued at {} by {}: nothing typed into pane {}, whose pid {pids} runs; once its turn ends {ends}, and it starts again once that pid has ended", text("at"), text("by"), text("handle"))
    } else {
        format!("queued at {} by {}: {} typed into pane {}; it fires once its turn ends and its process is gone", text("at"), text("by"), text("exit"), text("handle"))
    };
    if let Some(held) = doc.get("held").and_then(Value::as_str) { said.push_str(&format!("; held: {held}")); }
    said
}

/// Ok when `seat` runs no background work of its own that an exit would end, else Err naming it, or naming why it is
/// UNKNOWN (never read as none). `tail` is the pane's last lines when they read; `marks` the agent-row marks;
/// `censuses` the duty's bound alive and settle censuses (gen3 recut.py:303 passes both), without which a folded seat's
/// copied launches and copied prefix read UNKNOWN. `procs` is the process table and the seat's own processes: a background
/// shell the transcript launched and never saw end holds the relaunch only while a live tool process of the seat backs it
/// (crate::working::tool_process_of); with none, it ended unseen (12-12 07:49Z: fleet-rebuild-qwen-2 was refused for "7
/// shells" while no process ran under its shell snapshots). Unread or unnamed processes keep every shell, as before.
pub fn live_work(record: &Map<String, Value>, tail: Option<&str>, marks: &[String], censuses: Option<&Censuses>, procs: Option<(&Path, &[i64])>) -> Result<(), String> {
    let mut work: Vec<String> = tail.into_iter().flat_map(str::lines).map(str::trim)
        .filter(|l| marks.iter().any(|m| !m.is_empty() && l.starts_with(m.as_str())))
        .map(|l| format!("agent row \"{}\"", l.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect::<String>()))
        .collect();
    let text = |k: &str| record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let unknown = match (text("config_home"), text("session")) {
        (Some(home), Some(session)) => match live_transcript(home, text("launched_home"), session) {
            None => Some(format!("no transcript of session {session} under {home}")),
            Some(path) => match running_background_of(&path, censuses) {
                Ok(Some(mut running)) => {
                    if running.iter().any(|r| r.kind == "shell") {
                        if let Some(Ok(None)) = procs.map(|(root, pids)| crate::working::tool_process_of(root, pids)) {
                            running.retain(|r| r.kind != "shell");
                        }
                    }
                    work.extend(running.iter().map(|r| format!("{} {}", r.kind, r.what)));
                    None
                }
                Ok(None) => Some(format!("its transcript {} does not prove which background calls ended", path.display())),
                Err(why) => Some(format!("its transcript did not read ({why})")),
            },
        },
        (home, session) => {
            // Name only the field that is missing (12-11: qwen-2 had its config home and lacked only its session).
            let missing = [home.is_none().then_some("config home"), session.is_none().then_some("session")].into_iter().flatten().collect::<Vec<_>>().join(" and ");
            Some(format!("its record names no {missing}, so no transcript says what runs in the background"))
        }
    };
    if !work.is_empty() {
        return Err(format!("live background work ({})", work.join("; ")));
    }
    match unknown {
        Some(why) => Err(format!("whether background work runs is UNKNOWN: {why}")),
        None => Ok(()),
    }
}

/// The transcript the live process writes. Autoswitch's move points `config_home` at the fleet home before it queues
/// the relaunch and records `launched_home`, the home the live process was seen on; until the relaunch carries it, the
/// fleet home holds only an older copy (codex read-after 19fa3106). So the newer of the two homes' transcripts is read,
/// `launched_home` on a tie; with no `launched_home` it is `config_home`'s, as before. The start drops `launched_home`
/// (wake::rebind::record_start); one left from before that (a gen3 move's) loses to the record home's newer transcript,
/// and two homes whose `projects/` resolve to one folder hold one file, read through the record home, the one its process
/// runs on (12-12 one worker seat: the fleet home's path sent every census reader to a `sessions/` with no row for it).
fn live_transcript(home: &str, launched: Option<&str>, session: &str) -> Option<std::path::PathBuf> {
    let mtime = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let one = |a: &std::path::Path, b: &std::path::Path| matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y);
    let own = crate::facts::newest_transcript(home, session);
    match launched.filter(|l| *l != home).and_then(|l| crate::facts::newest_transcript(l, session)) {
        Some(live) if own.as_deref().is_none_or(|o| !one(&live, o) && mtime(&live) >= mtime(o)) => Some(live),
        _ => own,
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn queued_relaunch_refuses_path_traversal_seat_names() {
        let dir = std::env::temp_dir().join(format!("g5-w2-relaunchq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let records = dir.join("seats");
        std::fs::create_dir_all(&records).unwrap();

        let bad = "../victim";
        let victim = dir.join("victim.relaunch.queued");
        let mut doc = Map::new();
        doc.insert("seat".into(), json!(bad));
        std::fs::write(&victim, serde_json::to_vec(&doc).unwrap()).unwrap();

        assert!(write(&records, bad, &doc).is_err(), "write must refuse traversal seat");
        assert!(read(&records, bad).is_none(), "read must refuse traversal seat");
        remove(&records, bad);
        assert!(victim.exists(), "remove must not delete outside records_dir");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod missing_field_tests {
    use super::live_work;
    use serde_json::json;

    /// 12-11 (qwen-2): the record had its config home and lacked only its session, and the refusal said it named neither.
    #[test]
    fn the_unknown_names_only_the_field_that_is_missing() {
        let said = |rec: serde_json::Value| live_work(rec.as_object().unwrap(), None, &[], None, None).unwrap_err();
        let no_session = said(json!({"config_home": "/x"}));
        assert!(no_session.contains("names no session,") && !no_session.contains("config home"), "{no_session}");
        let no_home = said(json!({"session": "s"}));
        assert!(no_home.contains("names no config home,") && !no_home.contains("session,"), "{no_home}");
        assert!(said(json!({})).contains("names no config home and session,"));
    }
}
