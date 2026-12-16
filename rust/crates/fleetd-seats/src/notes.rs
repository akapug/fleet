//! The line a seat reads after fleet stopped its turn (gen3 `fleetd/seats/interrupts.py`, lead ruling 11-24).
//!
//! A freeze stops a seat's whole tree mid-request; when it thaws, the seat finds time gone and maybe a failed request, with
//! no word of why. So the freezer's caller leaves a note first: PENDING before the freeze, `typed` once a freeze record
//! this call wrote stands, else `failed` (a seat never reads that it was frozen when it was not).
//!
//! WHERE IT IS KEPT: `<global>/.state/interrupt-notes/<seat casefolded>.json`, a JSON list, locked by its `.lock` sibling:
//! gen3's file and record shape, which gen3's `interrupt-note` rung read (interrupts.py `peek`/`text`/`take`). A notes file
//! that will not read is never written over: [`leave`] refuses and writes nothing.
//!
//! THE READ AND THE CLAIM (gen3 `take` = `peek` + `consume`): duty 6's `interrupts.take` fact reads this file through
//! [`peek`], which renders each note with gen3's `text`, and the hosted `interrupt-note` rule claims exactly the ids it read
//! with a `consume_note` effect, which the hooks sink carries out through [`claim`] on this same file under the global dir.
//! So a note is said once: the claim runs before the line is published, and a note left since the read is not eaten.
//!
//! NOT CARRIED: the ambient DM copy gen3 posts (`interrupts._dm`); the file is the seat's copy and the one the rule reads.

use fleetd_infra::fs::{create_private_dirs, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Finite read bound for one seat's interrupt notes file (1 MiB).
const MAX_NOTES_BYTES: u64 = 1 << 20;

/// gen3 `interrupts.SUBDIR`.
pub fn path(global: &Path, seat: &str) -> PathBuf { global.join(".state").join("interrupt-notes").join(format!("{}.json", seat.to_lowercase())) }

fn checked_path(global: &Path, seat: &str) -> Result<PathBuf, String> {
    (crate::record::valid_name(seat) && !matches!(seat, "." | "..")).then(|| path(global, seat)).ok_or_else(|| format!("{seat:?} is not a valid seat name"))
}

/// What a note says: who stopped the seat, what asked, how to carry on, and for a freeze its horizon.
pub struct Ask<'a> {
    pub by: &'a str,
    pub asked: &'a str,
    pub carry_on: &'a str,
    pub session: Option<&'a str>,
    /// `Some(until)` for a freeze (gen3 `act="freeze"`), None for a typed key.
    pub freeze_until: Option<f64>,
}

fn squash(text: &str, max: usize) -> String { text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect() }

fn lock(where_: &Path) -> std::io::Result<LockGuard> {
    let lp = PathBuf::from(format!("{}.lock", where_.display()));
    LockGuard::exclusive_until(&lp, Instant::now() + Duration::from_millis(250), Duration::from_millis(10))
}

/// The notes on disk; None for no file. Err for a file that is there and will not read (gen3 `NotesUnreadable`).
fn read(where_: &Path) -> Result<Option<Vec<Value>>, String> {
    let bytes = match fleetd_infra::fs::read_no_follow(where_, MAX_NOTES_BYTES, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Array(items)) => Ok(Some(items)),
        Ok(other) => Err(format!("the notes file holds a JSON {}, not a list", if other.is_object() { "dict" } else { "value" })),
        Err(e) => Err(format!("JSONDecodeError: {e}")),
    }
}

fn stamp(v: Option<&Value>) -> String { v.and_then(Value::as_f64).and_then(crate::lifecycle::epoch_ts).unwrap_or_else(|| "None".into()) }

/// gen3 `text`: the line the stopped seat reads. A rest's note (`act` "rest", [`leave_rest`]) is gen5's: gen3 never told a
/// rested seat it rests, so a seat its own background task woke went on working (12-08 22:05Z to 02:12Z, seat-a).
fn text(rec: &Map<String, Value>) -> String {
    let s = |k: &str| rec.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    if rec.get("act").and_then(Value::as_str) == Some("rest") {
        return format!("fleet: you are RESTING, NOT by the user's word in this pane: at {} {} rested you ({}). {}", stamp(rec.get("at")), s("by"), s("asked"), s("carry_on"));
    }
    if rec.get("act").and_then(Value::as_str) == Some("freeze") {
        return format!("fleet: your process tree was FROZEN by fleet, NOT by the user. At {} {} froze it until {} at the latest ({}); \
                        you resumed where you stood when it thawed, and a request in flight then may have failed. {} Do not wait for \
                        the user on account of this freeze.", stamp(rec.get("at")), s("by"), stamp(rec.get("until")), s("asked"), s("carry_on"));
    }
    format!("fleet: your last turn was interrupted by fleet, NOT by the user. At {} {} typed one Escape into your pane ({}). \
             {} Do not wait for the user on account of this interrupt.", stamp(rec.get("at")), s("by"), s("asked"), s("carry_on"))
}

/// gen3 `peek` (a take's read, `unreadable=True`): the notes a take would claim, read under the lock and not consumed:
/// (id, the line, or None for a note the seat never reads: failed, or no sender named). A pending note waits for its
/// confirmation and is not here. A contested lock reads as no notes (the note waits for the next hook); Err: the seat
/// name is invalid or the file/lock is there and will not read.
pub fn peek(global: &Path, seat: &str) -> Result<Vec<(Value, Option<String>)>, String> {
    let where_ = checked_path(global, seat)?;
    match std::fs::symlink_metadata(&where_) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    }
    let _g = match lock(&where_) {
        Ok(g) => g,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => return Ok(Vec::new()),
        Err(e) => return Err(format!("interrupt-notes lock: {e}")),
    };
    Ok(read(&where_)?.unwrap_or_default().into_iter()
        .filter(|n| n.get("state").and_then(Value::as_str) != Some("pending"))
        .map(|n| {
            let rec = n.as_object().cloned().unwrap_or_default();
            let said = |k: &str| rec.get(k).and_then(Value::as_str).is_some_and(|v| !v.is_empty());
            let readable = rec.get("state").and_then(Value::as_str).unwrap_or("typed") == "typed" && said("by") && said("asked");
            (rec.get("id").cloned().unwrap_or(Value::Null), readable.then(|| text(&rec)))
        }).collect())
}

/// Why a [`claim`] took nothing: a named note is not there to take, or the file did not lock, read or write.
#[derive(Debug, PartialEq, Eq)]
pub enum Unclaimed { Missing(String), Io(String) }

/// gen3 `consume` as the `consume_note` settlement: every named non-pending note removed, or none (one id not there to
/// take returns `Unclaimed::Missing`). Unnamed notes stay; the file is removed when nothing is left.
pub fn claim(global: &Path, seat: &str, ids: &[String]) -> Result<(), Unclaimed> {
    let where_ = checked_path(global, seat).map_err(Unclaimed::Io)?;
    let _g = match lock(&where_) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Unclaimed::Missing(format!("interrupt notes dir is absent for seat {seat:?}"))),
        Err(e) => return Err(Unclaimed::Io(format!("interrupt-notes lock: {e}"))),
    };
    let notes = read(&where_).map_err(Unclaimed::Io)?.unwrap_or_default();
    let takeable = |n: &Value, id: &str| n.get("id").and_then(Value::as_str) == Some(id) && n.get("state").and_then(Value::as_str) != Some("pending");
    if let Some(gone) = ids.iter().find(|id| !notes.iter().any(|n| takeable(n, id))) {
        return Err(Unclaimed::Missing(format!("note {gone:?} is not available to consume for seat {seat:?}")));
    }
    let kept: Vec<Value> = notes.into_iter().filter(|n| !ids.iter().any(|id| takeable(n, id))).collect();
    if !kept.is_empty() { return write(&where_, &kept).map_err(Unclaimed::Io); }
    match std::fs::remove_file(&where_) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Unclaimed::Io(e.to_string())),
        _ => Ok(()),
    }
}

fn write(where_: &Path, notes: &[Value]) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(notes).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    replace_atomic(where_, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

/// gen3 `leave`: append one note in `state` and answer it. Nothing is written over a file that will not read.
pub fn leave(global: &Path, seat: &str, ask: &Ask<'_>, state: &str, now: f64) -> Result<Map<String, Value>, String> {
    let mut rec = note(seat, ask, state, now);
    if let Some(until) = ask.freeze_until { rec.insert("act".into(), json!("freeze")); rec.insert("until".into(), json!(until)); }
    append(global, seat, rec)
}

/// What a rest asks of the seat it holds, said once on its next prompt.
pub const REST_CARRY_ON: &str = "Finish the step in hand, checkpoint what you have, and end your turn. Start nothing new and do not \
    re-arm your waiter: a resting seat's `fleet chat wait` is refused. A background task's check-in is not work: read it, \
    stop it if it is yours to stop, and end the turn. The rest's end (`fleet seat rest <seat> --end`) brings you back.";

/// A rest's note (owner 12-08: "`fleet seat rest` records the rest, but the seat is never told"): `act` "rest", typed at
/// once (no key is sent, so there is nothing to confirm), read once by the `interrupt-note` rule on the seat's next prompt,
/// whatever starts that turn (a harness task check-in fires UserPromptSubmit too).
pub fn leave_rest(global: &Path, seat: &str, by: &str, because: &str, now: f64) -> Result<Map<String, Value>, String> {
    let carry_on = REST_CARRY_ON.replace("<seat>", seat);
    let ask = Ask { by, asked: because, carry_on: &carry_on, session: None, freeze_until: None };
    let mut rec = note(seat, &ask, "typed", now);
    rec.insert("act".into(), json!("rest"));
    append(global, seat, rec)
}

/// A rest's notes the seat has not read yet, taken back when the rest ends: a seat never reads that it rests when it does
/// not. -> how many were taken. No file is no notes.
pub fn forget_rest(global: &Path, seat: &str) -> Result<usize, String> {
    let where_ = checked_path(global, seat)?;
    match std::fs::symlink_metadata(&where_) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.to_string()),
        Ok(_) => {}
    }
    let _g = lock(&where_).map_err(|e| format!("interrupt-notes lock: {e}"))?;
    let notes = read(&where_)?.unwrap_or_default();
    let (rest, kept): (Vec<Value>, Vec<Value>) = notes.into_iter().partition(|n| n.get("act").and_then(Value::as_str) == Some("rest"));
    if rest.is_empty() { return Ok(0); }
    if kept.is_empty() { std::fs::remove_file(&where_).map_err(|e| e.to_string())?; } else { write(&where_, &kept)?; }
    Ok(rest.len())
}

fn note(seat: &str, ask: &Ask<'_>, state: &str, now: f64) -> Map<String, Value> {
    match json!({
        "id": format!("{}-{}-{}", seat.to_lowercase(), (now * 1e6) as i64, std::process::id()),
        "at": now, "seat": seat, "session": ask.session, "state": state,
        "by": squash(ask.by, 200), "asked": squash(ask.asked, 400), "carry_on": squash(ask.carry_on, 400),
    }) { Value::Object(m) => m, _ => unreachable!() }
}

fn append(global: &Path, seat: &str, rec: Map<String, Value>) -> Result<Map<String, Value>, String> {
    let where_ = checked_path(global, seat)?;
    if let Some(dir) = where_.parent() { create_private_dirs(dir).map_err(|e| e.to_string())?; }
    let _g = lock(&where_).map_err(|e| format!("interrupt-notes lock: {e}"))?;
    let mut notes = read(&where_).map_err(|why| format!("the interrupt notes of {seat} will not read ({why}); nothing was written"))?.unwrap_or_default();
    notes.push(Value::Object(rec.clone()));
    write(&where_, &notes)?;
    Ok(rec)
}

/// gen3 `mark`: a pending note's state set to `typed` or `failed`.
pub fn mark(global: &Path, seat: &str, id: &str, state: &str) -> Result<(), String> {
    let where_ = checked_path(global, seat)?;
    let _g = lock(&where_).map_err(|e| format!("interrupt-notes lock: {e}"))?;
    let mut notes = read(&where_)?.unwrap_or_default();
    let note = notes.iter_mut().find(|n| n.get("id").and_then(Value::as_str) == Some(id) && n.get("state").and_then(Value::as_str) == Some("pending"))
        .ok_or("the pending interrupt note was not found")?;
    note["state"] = json!(state);
    write(&where_, &notes)
}

