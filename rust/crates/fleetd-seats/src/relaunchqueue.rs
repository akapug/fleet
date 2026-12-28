//! AN EXIT TYPED INTO A RUNNING TURN DOES NOT WAIT FOR ITS END (Claude Code 2.1.358): with no background work it ends the
//! process at once, turn and all; with some, the exit question opens at once and stands after the work ends.
//!
//! A relaunch without `--now` types the family's exit text (`seats.relaunch_now_exit_text`, `/exit`) into the seat's pane by PID custody (crate::relaunchstop::custody_pane), through the one gated pane typer (the hold gate, and
//! nothing while a person's text stands in the box), with no Escape before it, and writes this queued
//! record. Nothing else waits in the request.
//!
//! THE FIRE is the seat waker's look (crate::waketick, every `bones.seat_wake.look_s`), [`step`] per record:
//! * the queued process still runs and its pane shows Claude Code's exit dialog (its "Background work is running"
//!   question, a `seats.blocking_prompts` row, whose menu draws `seats.relaunch_now_dialog`, "Exit and stop tasks";
//!   shown when background work runs, which the seat's own waiter always is; crate::relaunchstop::exit_dialog): the
//!   dialog is confirmed on that option only when no background work of its own is live ([`live_work`]); while some
//!   is, or its reading is UNKNOWN, Esc backs the dialog out and the record becomes a [`TURN_END`] one with
//!   [`WAITS`], nothing typed, so a relaunch never ends an agent or a shell mid-flight and the seat is never left
//!   deaf at the dialog. Both keys go through the one gated key door. `--force` confirms;
//! * every queued process has ended and the seat runs nothing: the seat is started again by the relaunch verb
//!   itself (its rest, proxy and placement refusals asked again), the same start `--now` makes; a refusal keeps the
//!   record and says why;
//! * every queued process has ended and the seat runs another one: another hand started it, so the record is
//!   dropped;
//! * an unread census or register: nothing is decided, the record stays.
//!
//! A PANE TOO NARROW TO READ TAKES NO EXIT. The ask has the pane made readable first
//! ([`crate::host::PaneHost::tail_readable`]); one that stays narrow is queued with nothing typed, [`WAITS`] saying
//! why, `--force` or not. A typed queue's pane gone narrow is fitted at the look, and one that stays so says it.
//!
//! A record stays in `fleet seat status` until it fires, and asking again joins it: its exit is typed once, and once more if it
//! was lost. Only one an agent asked of a Claude Code seat has an end: if it does not come by its door's
//! (crate::helperdoor `Door::end`), it is called off (duty/relaunch.rs `past_its_end`).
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
/// The pane-row marks of a live background agent (prior default of seats.relaunch_agent_row_marks).
pub const AGENT_MARKS: &[&str] = &["\u{25ef}"];
/// A vendor CLI's queue: nothing was typed, and it waits for the seat's turn to end (true when so).
pub const TURN_END: &str = "turn_end";
/// A Claude Code drain held by its seat's own background work: nothing was typed, and `live_work`'s words at the ask
/// say what it waits on. The look types the exit (by asking the relaunch again) at the first look the seat reads between
/// turns with none running.
pub const WAITS: &str = "waits";
/// When a [`TURN_END`] queue was first asked (epoch seconds): its `seats.relaunch_drain_s` runs from here, past which its
/// status names the pid that outlived the bound.
pub const QUEUED_AT: &str = "queued_at";

pub const QUIET_AT: &str = "quiet_at";
pub const TAKEN_BACK: &str = "taken_back";
/// Seconds from the quiet turn to the restart, past which the word is taken back (0: never).
pub const PROMISE_S: &str = "seats.restart_promise_s";
/// Marks a queued relaunch as a fresh start (memory bound, node bound, or explicit `--fresh`).
pub const FRESH_START: &str = "fresh_start";
/// Recorded on a fresh-start queue once its hours bound elapsed without the start coming.
pub const DRAIN_EXPIRED: &str = "drain_expired";
/// Hours a queued fresh start (memory or node bound) pauses new helper work before ending the pause (0: off).
pub const FRESH_START_DRAIN_H: &str = "seats.fresh_start_drain_h";
/// Default hours for [`FRESH_START_DRAIN_H`].
pub const FRESH_START_DRAIN_DEFAULT_H: f64 = 4.0;

#[derive(Clone, Debug, PartialEq)]
pub enum FreshStartDrain {
    /// A fresh start is queued and within its hours bound: ask no new helper work until it has started afresh.
    Draining {
        why: String,
        since: Option<f64>,
        bound_h: f64,
    },
    /// A fresh start is still queued, but the hours bound elapsed without the start coming: the pause ended, and `why` says so.
    Expired {
        why: String,
        since: f64,
        bound_h: f64,
    },
}

impl FreshStartDrain {
    pub fn is_draining(&self) -> bool {
        matches!(self, Self::Draining { .. })
    }

    pub fn why(&self) -> &str {
        match self {
            Self::Draining { why, .. } | Self::Expired { why, .. } => why,
        }
    }
}

/// Read `seats.fresh_start_drain_h` from a settings map, falling back to [`FRESH_START_DRAIN_DEFAULT_H`].
pub fn fresh_start_drain_h(values: &Map<String, Value>) -> f64 {
    values
        .get(FRESH_START_DRAIN_H)
        .and_then(Value::as_f64)
        .filter(|h| h.is_finite() && *h >= 0.0)
        .unwrap_or(FRESH_START_DRAIN_DEFAULT_H)
}

fn format_hours(h: f64) -> String {
    if (h - h.round()).abs() < 1e-9 {
        format!("{}h", h.round() as i64)
    } else {
        format!("{h:.1}h")
    }
}

fn bound_detail(doc: &Map<String, Value>) -> String {
    let args: Vec<&str> = doc
        .get("args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for pair in args.windows(2) {
        if pair[0] == "--why" && !pair[1].trim().is_empty() {
            return pair[1].trim().to_owned();
        }
    }
    if let Some(why) = doc.get("why").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return why.to_owned();
    }
    if args.contains(&"--fresh") {
        return "--fresh".to_owned();
    }
    "memory or node bound".to_owned()
}

/// Whether `doc` represents a queued fresh start (memory bound, node bound, or explicit `--fresh`).
pub fn is_fresh_start(doc: &Map<String, Value>) -> bool {
    if doc.get(FRESH_START).and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let matches_bound = |text: &str| {
        text.contains("memory bound:")
            || text.contains(crate::seatmem::CEILING_KEY)
            || text.contains(crate::seatmem::NODES_KEY)
    };
    if doc.get("why").and_then(Value::as_str).is_some_and(matches_bound) {
        return true;
    }
    doc.get("args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|arg| arg == "--fresh" || matches_bound(arg))
}

/// When a queued relaunch was first queued (epoch seconds), from `queued_at` else ISO `at`.
pub fn queued_epoch(doc: &Map<String, Value>) -> Option<f64> {
    doc.get(QUEUED_AT)
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite())
        .or_else(|| {
            doc.get("at")
                .and_then(Value::as_str)
                .and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc)
                .map(|t| t.as_unix_f64())
        })
}

/// Judge a queued relaunch document directly (the core of [`fresh_start_drain`]).
pub fn fresh_start_drain_of(doc: &Map<String, Value>, now: f64, bound_h: f64) -> Option<FreshStartDrain> {
    if !bound_h.is_finite() || bound_h <= 0.0 || !is_fresh_start(doc) {
        return None;
    }
    let detail = bound_detail(doc);
    let hours = format_hours(bound_h);
    let since = queued_epoch(doc);
    if let Some(since) = since {
        if now - since >= bound_h * 3600.0 {
            return Some(FreshStartDrain::Expired {
                why: format!("fresh-start drain pause ended after {hours} ({FRESH_START_DRAIN_H}): queued relaunch never came ({detail})"),
                since,
                bound_h,
            });
        }
    }
    Some(FreshStartDrain::Draining {
        why: format!("drains for its fresh start ({detail}; bound {hours} via {FRESH_START_DRAIN_H})"),
        since,
        bound_h,
    })
}

pub fn fresh_start_drain(records_dir: &Path, seat: &str, now: f64, bound_h: f64) -> Option<FreshStartDrain> {
    if !bound_h.is_finite() || bound_h <= 0.0 {
        return None;
    }
    let doc = read(records_dir, seat)?;
    fresh_start_drain_of(&doc, now, bound_h)
}

/// Whether `seat` is still promised a restart: one is queued and its word was not taken back. Whether it holds new work off
/// the seat now is [`crate::helperdoor::pauses`].
pub fn promised(records_dir: &Path, seat: &str) -> bool {
    read(records_dir, seat).is_some_and(|d| !d.contains_key(TAKEN_BACK))
}

/// What the seat's running turn is told as it ends for its restart, or None: written by the waker's look, read at each
/// PostToolUse of the seat's own.
pub fn ends_turn(records_dir: &Path, seat: &str) -> Option<String> {
    let doc = read(records_dir, seat).filter(|d| d.contains_key(ENDS_TURN) && !d.contains_key(TAKEN_BACK))?;
    let by = doc.get("by").and_then(Value::as_str).unwrap_or("?");
    Some(format!("This seat restarts now (asked by {by}); fleet ended the turn here, between two tool calls. You go on in the new process, and its first turn lists each helper to continue."))
}

/// The ask behind a seat's down reading when a restart WAS ASKED FOR but never came back: its promise elapsed
/// (`TAKEN_BACK` set) and the seat is still down. `None` when no restart stands, or when its promise still stands
/// (then [`promised`] is true and [`phrase`] answers it). The words are the queue's own ([`phrase`]), so the row can
/// say "restart asked at ..., not back" instead of the plain CRASHED row.
pub fn not_back(records_dir: &Path, seat: &str) -> Option<String> {
    read(records_dir, seat)
        .filter(|d| d.contains_key(TAKEN_BACK))
        .map(|d| phrase(&d))
}

/// The restart fleet owes a seat whose process is gone: whether it is still inside `bound_s` of the exit fleet typed (else
/// of the relaunch `intent`, its time and who asked), and the words for it. None where fleet ended nothing: a queue that
/// typed nothing leaves an exit the seat's own. `bound_s` at or below 0 never runs out.
pub fn owed_restart(records_dir: &Path, seat: &str, intent: Option<(f64, String)>, bound_s: f64, now: f64) -> Option<(bool, String)> {
    let queued = read(records_dir, seat);
    let typed = queued.as_ref().and_then(|d| Some((d.get(TYPED_AT)?.as_f64()?, d.get("by").and_then(Value::as_str).unwrap_or("unknown").to_owned())));
    let held = queued.as_ref().filter(|d| typed.is_some() && d.contains_key(REFUSED_AT)).and_then(|d| d.get("held")).and_then(Value::as_str);
    let (since, by) = typed.or(intent)?;
    let at = crate::record::epoch_ts(since).unwrap_or_else(|| "an unread time".to_owned());
    Some(match held {
        Some(why) => (false, format!("the restart asked by {by} at {at} {}: {why}", crate::state::NOT_BACK)),
        None if bound_s > 0.0 && now - since > bound_s => (false, format!("the restart asked by {by} {}: no process {bound_s:.0} s after {at} ({PROMISE_S})", crate::state::NOT_BACK)),
        None => (true, format!("it is restarting since {at}, asked by {by}")),
    })
}

/// Set on a queue once its seat was told, inside a long turn, to end it ([`LONG_TURN_S`]).
pub const LONG_TURN_TOLD: &str = "long_turn_told";
/// Seconds a seat's own turn may run under a queued restart before the seat is told to end it (0: never).
pub const LONG_TURN_S: &str = "seats.restart_long_turn_s";
/// Why the queue's restart door is held shut (a version alone, or another lead's restart first), in words. The promise may be
/// taken back meanwhile; the door that then opens gives it anew (duty/relaunch.rs `queued_door`).
pub const DOOR_HELD: &str = "door_held";
/// Set by the seat waker's look once the restart's end has come and the seat's own turn still runs: fleet's PostToolUse hook
/// reads it ([`ends_turn`]) and ends that turn between two tool calls, so that the exit goes into no running turn.
pub const ENDS_TURN: &str = "ends_turn";
/// When the queue's exit was typed.
pub const TYPED_AT: &str = "typed_at";
/// Set once a typed exit that was lost went back to wait for its turn's end: it is typed once more, never a third time.
pub const TYPED_AGAIN: &str = "typed_again";
/// Set once a look read the exit question of the typed exit: gone later with the process living, somebody answered Stay,
/// and an asked restart is not typed again. Fleet's own Esc takes it off, and a fresh typing writes a queue without it.
pub const QUESTION_SEEN: &str = "question_seen";
/// When a seat was last told that its version-only restart waits.
pub const SAID_AT: &str = "said_at";
/// Set on a queue once the seat's lead was told that what it waits on does not read.
pub const LEAD_TOLD: &str = "lead_told";
/// Epoch seconds when a refused restart was last held by `hold_refused`.
pub const REFUSED_AT: &str = "refused_at";
/// Latest hook edge timestamp when a refused restart was last checked, so idle ticks at the same turn end do not spin.
pub const REFUSED_EDGE: &str = "refused_edge";
/// Why a restart was last refused, as `hold_refused` said it into the relaunch log: the same reason is not said again at each
/// turn end the queue is asked at.
pub const REFUSED_WHY: &str = "refused_why";
/// UTC day (`epoch / 86400`) when `tell_refused` last notified the seat/lead for this queued refusal.
pub const REFUSED_TOLD_DAY: &str = "refused_told_day";
/// The words of a reading that cannot tell whether background work runs. It is never read as none, nor as work whose time
/// is up: a restart that meets it stays queued, and only an explicit `--now` goes past it.
pub const UNKNOWN: &str = "whether background work runs is UNKNOWN";

/// Whether `why` is, or carries, a reading that cannot tell.
pub fn unknown(why: &str) -> bool { why.contains(UNKNOWN) }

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

// writes: fleet's own
pub fn write(records_dir: &Path, seat: &str, doc: &Map<String, Value>) -> Result<(), String> {
    let p = checked_path(records_dir, seat)?;
    let _ = crate::home::create_private_dir(records_dir);
    // A re-ask writes a new record over the old one: the promise's clock and its take-back are the seat's, not the ask's.
    let mut doc = doc.clone();
    if let Some(was) = read(records_dir, seat) {
        for key in [QUIET_AT, TAKEN_BACK, QUEUED_AT, DOOR_HELD, TYPED_AGAIN, SAID_AT, FRESH_START, DRAIN_EXPIRED, LONG_TURN_TOLD, REFUSED_WHY, REFUSED_TOLD_DAY] {
            if let Some(v) = was.get(key) { doc.entry(key).or_insert_with(|| v.clone()); }
        }
    }
    crate::wake::write_atomic_json(&p, &Value::Object(doc))
}

/// The door of a queued ask opened: its hold, its take-back and its promise's clock end, which [`write`] would keep.
// writes: fleet's own
pub fn give_word_anew(records_dir: &Path, seat: &str, doc: &mut Map<String, Value>) -> Result<(), String> {
    for key in [DOOR_HELD, TAKEN_BACK, QUIET_AT] { doc.remove(key); }
    crate::wake::write_atomic_json(&checked_path(records_dir, seat)?, &Value::Object(doc.clone()))
}

/// What the home's refresh (crate::desk) said to a start that was then refused, for the first turn of the one that comes.
const HOME: &str = "home";

pub fn home_line(records_dir: &Path, seat: &str) -> Option<String> {
    read(records_dir, seat)?.get(HOME)?.as_str().map(str::to_owned)
}

pub fn keep_home_line(records_dir: &Path, seat: &str, line: &str) {
    let Some(mut doc) = read(records_dir, seat) else { return };
    doc.insert(HOME.to_owned(), json!(line));
    // The relaunch log has the line too, so a write that fails loses only its place in the first turn.
    let _ = write(records_dir, seat, &doc);
}

// writes: fleet's own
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
        format!("queued at {} by {}: nothing typed into pane {}, while {waits}; at the first look its pane is readable and its turn has ended with no background work of its own, or, with its restart door open, past the door's bounds (seats.restart_helpers_wait_s, then seats.restart_helpers_cut_s), {} is typed, and it starts again once its process is gone", text("at"), text("by"), text("handle"), text("exit"))
    } else if doc.get(TURN_END).and_then(Value::as_bool) == Some(true) {
        let ends = match text("exit") { "" | "?" => "its pane's process is ended".to_owned(), exit => format!("{exit} is typed") };
        let pids = pids(doc).iter().map(|(p, _)| p.to_string()).collect::<Vec<_>>().join(", ");
        format!("queued at {} by {}: nothing typed into pane {}, whose pid {pids} runs; once its turn ends {ends}, and it starts again once that pid has ended", text("at"), text("by"), text("handle"))
    } else {
        format!("queued at {} by {}: {} typed into pane {}; it fires once its turn ends and its process is gone", text("at"), text("by"), text("exit"), text("handle"))
    };
    if let Some(held) = doc.get("held").and_then(Value::as_str) { said.push_str(&format!("; held: {held}")); }
    if let Some(expired) = doc.get(DRAIN_EXPIRED).and_then(Value::as_str) {
        said.push_str(&format!("; {expired}"));
    } else if doc.contains_key(TAKEN_BACK) {
        said.push_str("; it did not come in time, so the seat was told to go on working");
    }
    said
}

/// Ok when `seat` runs no background work of its own that an exit would end, else Err naming it, or naming why it is UNKNOWN (never read as none).
pub fn live_work(record: &Map<String, Value>, tail: Option<&str>, marks: &[String], censuses: Option<&Censuses>, procs: Option<(&Path, &[i64])>, unmatched_over: bool) -> Result<(), String> {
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
                        match procs.map(|(root, pids)| (crate::working::tool_process_of(root, pids), root, pids)) {
                            Some((Ok(None), _, _)) => running.retain(|r| r.kind != "shell"),
                            Some((Ok(Some(_)), root, pids)) => {
                                let (held, unmatched) = crate::working::held_tasks(root, pids);
                                running.retain(|r| r.kind != "shell" || match &r.task {
                                    Some(task) if held.contains(task) => true,
                                    Some(_) if !unmatched => false,
                                    _ => !unmatched_over,
                                });
                            }
                            _ => {}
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
        Some(why) => Err(format!("{UNKNOWN}: {why}")),
        None => Ok(()),
    }
}

/// The background commands [`live_work`]'s words name, for the first turn of a restart that ended them; its helpers are
/// listed by crate::helperdoor.
pub fn shells_in(why: &str) -> Option<String> {
    let named = why.strip_prefix("live background work (")?.strip_suffix(')')?;
    let shells: Vec<&str> = named.split("; ").filter_map(|w| w.strip_prefix("shell ")).collect();
    (!shells.is_empty()).then(|| shells.join("; "))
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
        let said = |rec: serde_json::Value| live_work(rec.as_object().unwrap(), None, &[], None, None, false).unwrap_err();
        let no_session = said(json!({"config_home": "/x"}));
        assert!(no_session.contains("names no session,") && !no_session.contains("config home"), "{no_session}");
        let no_home = said(json!({"session": "s"}));
        assert!(no_home.contains("names no config home,") && !no_home.contains("session,"), "{no_home}");
        assert!(said(json!({})).contains("names no config home and session,"));
    }
}

#[cfg(test)]
mod fresh_start_drain_tests {
    use super::*;

    // danger: stuck: a seat whose fresh start is queued never goes idle if its drain pause is missing or never expires
    #[test]
    fn fresh_start_drain_covers_memory_and_node_bounds_ends_on_removal_and_expires_after_hours() {
        let dir = std::env::temp_dir().join(format!("g5-fresh-drain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t0 = 1_800_000_000.0;

        assert_eq!(fresh_start_drain(&dir, "seat-a", t0, 4.0), None);

        // Plain relaunch (not memory/node bound, not --fresh) is not a fresh-start drain.
        let plain = record("seat-a", &["seat-a".into()], "lead", "2026-12-24T11:26:00Z", "p", "/exit", &BTreeMap::new(), false);
        write(&dir, "seat-a", &plain).unwrap();
        assert_eq!(fresh_start_drain(&dir, "seat-a", t0, 4.0), None);

        // Node bound (Devin message nodes over seat.devin_resume_max_nodes).
        let mut node_doc = record(
            "seat-a",
            &["seat-a".into(), "--expect-pid".into(), "42".into(), "--keep-rest".into(), "--why".into(),
              "memory bound: 25798 message nodes over 20000 (seat.devin_resume_max_nodes)".into()],
            "fleetd", "2026-12-24T11:26:00Z", "p", "", &BTreeMap::new(), false,
        );
        node_doc.insert(QUEUED_AT.into(), json!(t0));
        write(&dir, "seat-a", &node_doc).unwrap();
        let got = fresh_start_drain(&dir, "seat-a", t0 + 1800.0, 4.0).expect("draining");
        assert!(got.is_draining() && got.why().contains("drains for its fresh start") && got.why().contains("25798"), "{got:?}");

        // Past the hours bound if the start never came: pause ends and says so.
        let expired = fresh_start_drain(&dir, "seat-a", t0 + 4.0 * 3600.0 + 1.0, 4.0).expect("expired");
        assert!(matches!(expired, FreshStartDrain::Expired { .. }) && expired.why().contains("4h") && expired.why().contains(FRESH_START_DRAIN_H), "{expired:?}");

        // Bound 0 turns pause off.
        assert_eq!(fresh_start_drain(&dir, "seat-a", t0 + 60.0, 0.0), None);

        // Memory bound (seats.memory_ceiling_mb) also drains and clears once removed after the start.
        let mut mem_doc = record(
            "seat-a",
            &["seat-a".into(), "--why".into(), "memory bound: 12000 MB over 10240 MB (seats.memory_ceiling_mb)".into()],
            "fleetd", "2026-12-24T11:26:00Z", "p", "/exit", &BTreeMap::new(), false,
        );
        mem_doc.insert(QUEUED_AT.into(), json!(t0));
        write(&dir, "seat-a", &mem_doc).unwrap();
        assert!(fresh_start_drain(&dir, "seat-a", t0 + 600.0, 4.0).is_some_and(|d| d.is_draining()));
        remove(&dir, "seat-a");
        assert_eq!(fresh_start_drain(&dir, "seat-a", t0 + 600.0, 4.0), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
