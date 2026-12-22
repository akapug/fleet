//! THE FIRE is the seat waker's look (crate::waketick, every `bones.seat_wake.look_s`), [`step`] per record: * the
//! queued process still runs and its pane shows Claude Code's exit dialog (its "Background work is running"
//! question, a `seats.blocking_prompts` row, whose menu draws `seats.relaunch_now_dialog`, "Exit and stop tasks";
//! shown when background work runs, which the seat's own waiter always is; crate::relaunchstop::exit_dialog): the
//! dialog is confirmed on that option only when no background work of its own is live ([`live_work`]); while some
//! is, or its reading is UNKNOWN, Esc backs the dialog out and the record becomes a [`TURN_END`] one with
//! [`WAITS`], nothing typed, so a relaunch never ends an agent or a shell mid-flight and the seat is never left
//! deaf at the dialog. Both keys go through the one gated key door. `--force` confirms; * every queued process has
//! ended and the seat runs nothing: the seat is started again by the relaunch verb itself (its rest, proxy and
//! placement refusals asked again), the same start `--now` makes; a refusal keeps the record and says why; * every
//! queued process has ended and the seat runs another one: another hand started it, so the record is dropped; * an
//! unread census or register: nothing is decided, the record stays.
//!
//! No record expires: it stays in `fleet seat status` until it fires, and asking again re-types the exit and replaces it.
//!
//! THE CLASS: that work REFUSED the ask instead. Busy lead seats nearly always run subagents, so the Orca seat roll
//! (crate::orcaroll) asked six of them every look, every ask was refused, none ever moved, and each refused ask
//! re-read the lead's whole transcript (0.14-2.2 GB; the background scan's cache held no lead transcript,
//! crate::foldswitch), 4.9 GB a look.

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
/// A Claude Code drain held by its seat's own background work: nothing was typed, and `live_work`'s words at the ask
/// say what it waits on. The look types the exit (by asking the relaunch again) at the first look the seat reads between
/// turns with none running.
pub const WAITS: &str = "waits";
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
    let mut said = if let Some(waits) = doc.get(WAITS).and_then(Value::as_str) {
        format!("queued at {} by {}: nothing typed into pane {}, while {waits}; at the first look its turn has ended with no background work of its own, {} is typed, and it starts again once its process is gone", text("at"), text("by"), text("handle"), text("exit"))
    } else if doc.get(TURN_END).and_then(Value::as_bool) == Some(true) {
        let ends = match text("exit") { "" | "?" => "its pane's process is ended".to_owned(), exit => format!("{exit} is typed") };
        let pids = pids(doc).iter().map(|(p, _)| p.to_string()).collect::<Vec<_>>().join(", ");
        format!("queued at {} by {}: nothing typed into pane {}, whose pid {pids} runs; once its turn ends {ends}, and it starts again once that pid has ended", text("at"), text("by"), text("handle"))
    } else {
        format!("queued at {} by {}: {} typed into pane {}; it fires once its turn ends and its process is gone", text("at"), text("by"), text("exit"), text("handle"))
    };
    if let Some(held) = doc.get("held").and_then(Value::as_str) { said.push_str(&format!("; held: {held}")); }
    said
}

/// Ok when `seat` runs no background work of its own that an exit would end, else Err naming it, or naming why it is UNKNOWN (never read as none).
pub fn live_work(record: &Map<String, Value>, tail: Option<&str>, marks: &[String], censuses: Option<&Censuses>, procs: Option<(&Path, &[i64])>) -> Result<(), String> {
    let mut work: Vec<String> = tail.into_iter().flat_map(str::lines).map(str::trim)
        .filter(|l| marks.iter().any(|m| !m.is_empty() && l.starts_with(m.as_str())))
        .map(|l| format!("agent row \"{}\"", l.split_whitespace().filter(|w| !elapsed(w)).collect::<Vec<_>>().join(" ").chars().take(80).collect::<String>()))
        .collect();
    // A row the pane shows already answers: the transcript, which on a lead seat runs to gigabytes, is not read for it.
    if !work.is_empty() {
        return Err(format!("live background work ({})", work.join("; ")));
    }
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
            // Name only the field that is missing.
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

/// A row's running time ("2h", "38m", "27s"): dropped from the words that name the row, so a queue held by it says so once,
/// not once a look as its clock moves.
fn elapsed(word: &str) -> bool {
    let digits = word.trim_end_matches(['h', 'm', 's']);
    digits.len() < word.len() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// The transcript the live process writes.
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
