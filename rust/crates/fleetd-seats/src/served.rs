//! SERVED ([`served_turn`]) is a model's answer in the seat's own transcript: no API error, no row Claude Code wrote itself
//! (model `<synthetic>`), no tool result, no hook call. The first one after a wall ends that wall's rest
//! ([`end_by_served_turn`]), whichever pass or door meets it first.
//!
//! THE LOGIN A PROCESS USES ([`running_login`]) is not where its home points: the fleet home is a link the account
//! switch moves, and a process that started before the move may still hold the old login. It is proven by the
//! process's start, and UNKNOWN when nothing proves it. A transcript's `session-owner` row names whose the
//! conversation is, never the login. No credential file is opened here.
use crate::wake::{read, rest, Reader};
use crate::walldoor::{Door, BY, ROLE};
use serde_json::{Map, Value};
use std::path::Path;

/// How much of a transcript's end is read for its newest answer.
const TAIL_BYTES: u64 = 256 * 1024;

fn text<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// Whether a seat of this record writes a Claude Code transcript of its own.
pub fn own_transcript(record: &Map<String, Value>) -> bool {
    matches!(record.get("harness").and_then(Value::as_str), None | Some("claude" | crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY))
}

/// A main-chain transcript row a model answered.
fn served(row: &Value) -> bool {
    row["type"] == "assistant" && row["isSidechain"] != true && row["isApiErrorMessage"] != true && row["isVirtual"] != true
        && row["message"]["model"] != "<synthetic>"
}

/// The seat's newest served turn after `since`: (when, the words), `Ok(None)` when its transcript shows none, `Err` when no
/// transcript of its own reads.
pub fn served_turn(record: &Map<String, Value>, since: f64) -> Result<Option<(f64, String)>, String> {
    let (home, session) = (text(record, "config_home").ok_or("its record names no config home")?, text(record, "session").ok_or("its record names no session")?);
    let path = crate::facts::newest_transcript(home, session).ok_or("no transcript of its session reads")?;
    let lines = crate::gather::tail_lines(&path, TAIL_BYTES).ok_or("its transcript does not read")?;
    let at = lines.iter().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(served)
        .and_then(|row| row["timestamp"].as_str().and_then(crate::health::rfc3339));
    Ok(at.filter(|at| *at > since).map(|at| (at, format!("its transcript recorded an assistant turn at {}", rest::epoch_ts(at)))))
}

/// When the link `home` was last pointed somewhere (autoswitch's own reading of a switch), None for a home that is no link.
pub fn home_moved(home: &Path) -> Option<f64> {
    let meta = std::fs::symlink_metadata(home).ok().filter(|m| m.file_type().is_symlink())?;
    Some(meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64())
}

/// The account `record`'s running process is proven to use, and how; `Err` says why it is UNKNOWN. `started`: when each
/// process of the seat started, empty when a whole census proves none runs, `Err` when that does not read.
pub fn running_login(record: &Map<String, Value>, started: &Result<Vec<f64>, String>) -> Result<(String, String), String> {
    let home = Path::new(text(record, "config_home").ok_or("its record names no config home")?);
    let account = crate::rehome::account_of(home).ok_or("the login its home names does not read")?;
    let Some(moved) = home_moved(home) else { return Ok((account, "its own config home, which no switch moves".into())) };
    match started {
        Err(why) => Err(why.clone()),
        Ok(starts) if starts.is_empty() => Ok((account, "no process of it runs, and a new one reads its home".into())),
        Ok(starts) if starts.iter().all(|at| *at >= moved) => Ok((account, format!("its process started after its home moved at {}", rest::epoch_ts(moved)))),
        Ok(_) => Err(format!("its home moved onto {account} at {}, and its process started before that, so it may hold the old login", rest::epoch_ts(moved))),
    }
}

/// Whether a model answered the seat after `since`, in words, for a reader that needs no reason why none is shown.
pub fn answered_since(record: &Map<String, Value>, since: f64) -> Option<String> {
    if !own_transcript(record) { return None; }
    served_turn(record, since).ok().flatten().map(|(_, how)| how)
}

/// A SERVED TURN ENDS THE WALL REST it came after: the wall door's own rest, or a hand's wall rest it holds
/// ([`Door::adopt`]). The proof runs from the refusal the rest was written for, so a turn served before the door wrote the
/// rest counts too. The entry keeps the walled account and its date: the turn says nothing about an account the home left.
/// -> None when nothing is ended, else the ending's words.
pub fn end_by_served_turn(global: &Path, seat: &str, record: &Map<String, Value>, now: f64) -> Option<Result<String, String>> {
    let Reader::Read(standing) = read::rest_record(global, seat) else { return None };
    if standing.ended.is_some() || !own_transcript(record) { return None; }
    let door = Door::new(global);
    let entry = door.held()?.get(seat).and_then(Value::as_object).filter(|e| e.get("rest_at").and_then(Value::as_f64) == Some(standing.at)).cloned();
    if entry.is_none() && !(standing.by == BY && standing.role.as_deref() == Some(ROLE)) { return None; }
    let since = entry.as_ref().and_then(|e| e.get("since")).and_then(Value::as_f64).unwrap_or(standing.at);
    let (turn, how) = served_turn(record, since).ok()??;
    let walled = entry.as_ref().and_then(|e| e.get("account")).and_then(Value::as_str);
    let on = text(record, "config_home").and_then(|home| crate::rehome::account_of(Path::new(home)));
    let on = match (walled, on) {
        (Some(walled), Some(on)) if !on.eq_ignore_ascii_case(walled) => format!(", with its home on {on}; the wall of {walled} stands on that account until its own date"),
        _ => String::new(),
    };
    Some(door.close_run_past(seat, &standing, &format!("a model answered it after the wall ({how}){on}"), turn, now))
}
