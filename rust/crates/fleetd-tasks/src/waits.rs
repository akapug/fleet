
use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

/// Which sensor a [`Wait`] came from. A caller groups by this and never by the shape of the clause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A row the seat owes an answer to (INBOUND `fleet chat pending`).
    Row,
    /// A meld whose move is the seat's (`fleet chat meld status`).
    Meld,
    /// An ask the seat sent that stands unanswered (OUTBOUND `OWED`, kept in [`Reading::outbound_asks`]).
    Ask,
    /// An active (non-held, non-stood-down) open task row past its due (kept in [`Reading::late_tasks`]).
    Task,
}

/// One wait item: its rendered clause, sensor kind, and the epoch second its waiting began.
#[derive(Clone, Debug, PartialEq)]
pub struct Wait {
    pub kind: Kind,
    pub what: String,
    pub at: f64,
}

/// Eight-character row id prefix accepted by `fleet chat ack`.
fn id8(id: &str) -> String {
    id.chars().take(8).collect()
}

/// One seat's reading: who waits on it (`waits`), outbound unanswered asks it sent (`outbound_asks`),
/// its own active past-due tasks (`late_tasks`), and every arm that did NOT read (`faults`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    /// Who waits on the seat (`Kind::Row` INBOUND pending + `Kind::Meld`), oldest first.
    pub waits: Vec<Wait>,
    /// Asks the seat sent that stand unanswered (`Kind::Ask`, recipient owes ME), oldest first.
    pub outbound_asks: Vec<Wait>,
    /// Active (non-held, non-stood-down) open task rows of the seat past their due, oldest due first.
    pub late_tasks: Vec<Wait>,
    /// Why an arm did not read. Empty is not the same as a read that found nothing.
    pub faults: Vec<String>,
}

/// Who waits for each of `seats` at `now` (epoch seconds), oldest first: [`Reading::waits`] alone, in one pass of the chat for all of them and with no read of the task record.
pub fn for_seats(global_dir: &Path, chat_dir: &Path, seats: &[String], now: f64) -> BTreeMap<String, Reading> {
    let (_, state_root) = fleetd_chat::store::resolve_store_paths(global_dir, None);
    let store = fleetd_chat::store::ChatStore::new(chat_dir, state_root).with_settings_root(global_dir);
    let chat = fleetd_chat::settings::Settings::new(global_dir);
    let pending = fleetd_chat::pending::Pending { store: &store, settings: &chat };
    let take_after = fleetd_chat::meld::converge::DEFAULT_WINDOW_S;
    let mut owed = pending.comms_owed_rows_of(seats);
    let mut out = BTreeMap::new();
    for seat in seats {
        let mut reading = Reading::default();
        // Read melds FIRST so a meld room's rows from `comms_owed_rows` are not counted a second time.
        let mut meld_rooms: Vec<String> = Vec::new();
        let (melds, meld_faults) = fleetd_chat::meld::owed_melds(&store, &chat, seat, take_after, now as i64);
        for meld in melds {
            meld_rooms.push(meld.room.clone());
            reading.waits.push(Wait {
                kind: Kind::Meld,
                what: format!("{} ({}, {})", meld.room, meld.why, fleetd_infra::time::ago_words(meld.waited_m * 60)),
                at: now - meld.waited_m as f64 * 60.0,
            });
        }
        reading.faults.extend(meld_faults);
        // INBOUND `fleet chat pending`: rows the seat owes an answer to.
        match owed.remove(seat).unwrap_or_else(|| Err("the owed rows did not read".into())) {
            Ok((_, rows, _)) => {
                for row in rows.into_iter().filter(|row| !meld_rooms.contains(&row.room)) {
                    let Some(at) = row.at.map(|at| at as f64) else { continue };
                    reading.waits.push(Wait { kind: Kind::Row, what: format!("{} ← {} ({})", id8(&row.id), row.from, row.room), at });
                }
            }
            Err(why) => reading.faults.push(format!("the rows you owe an answer to did not read: {why}")),
        }
        reading.waits.sort_by(|a, b| a.at.total_cmp(&b.at));
        out.insert(seat.clone(), reading);
    }
    out
}

/// Everything waiting on `seat` at `now` (epoch seconds), oldest first, with outbound asks and own
/// past-due tasks kept apart, plus any arm that did not read. Reuses `tasks` when its root matches
/// `global_dir` so warm resident callers do not reopen and re-fold the task ledger on every refresh.
pub fn on_seat(global_dir: &Path, chat_dir: &Path, seat: &str, now: f64, tasks: Option<&crate::Tasks>) -> Reading {
    let seat = seat.trim();
    if seat.is_empty() {
        return Reading::default();
    }
    let mut reading = for_seats(global_dir, chat_dir, std::slice::from_ref(&seat.to_owned()), now).remove(seat).unwrap_or_default();

    let (_, state_root) = fleetd_chat::store::resolve_store_paths(global_dir, None);
    let store = fleetd_chat::store::ChatStore::new(chat_dir, state_root).with_settings_root(global_dir);
    let chat = fleetd_chat::settings::Settings::new(global_dir);
    let pending = fleetd_chat::pending::Pending { store: &store, settings: &chat };

    // OUTBOUND `OWED` asks the seat sent (recipient owes ME): kept apart from `waits`.
    let (asks, ask_faults) = pending.owed_asks(seat, now);
    for ask in asks {
        let at = ask.ts.as_ref().and_then(|ts| fleetd_chat::pending::epoch(Some(ts)));
        let waited = at.map(|t| format!(" {}", fleetd_infra::time::ago_words(now as i64 - t))).unwrap_or_default();
        reading.outbound_asks.push(Wait { kind: Kind::Ask, what: format!("{} → {}{}", id8(&ask.id), ask.to, waited), at: at.map_or(now, |t| t as f64) });
    }
    for fault in ask_faults {
        reading.faults.push(format!("your asks that wait an answer did not read: {} {} {}", fault.kind, fault.r#where, fault.reason));
    }

    // Active (non-held, non-stood-down) open rows past their due stay apart from `waits`.
    let rows_res = match tasks {
        Some(t) if t.root() == global_dir => t.open_rows_of(seat),
        _ => crate::Tasks::open(global_dir).open_rows_of(seat),
    };
    match rows_res {
        Ok(rows) => reading.late_tasks.extend(rows_past_due(&rows, now)),
        Err(why) => reading.faults.push(format!("your rows past their due did not read: {why}")),
    }
    reading.outbound_asks.sort_by(|a, b| a.at.total_cmp(&b.at));
    reading
}

/// The seat's active open rows whose due has passed, oldest due first. Stood-down, held, or dropped rows
/// are excluded (`actuator::row_hold_or_drop`), and a row with no readable due stays out.
fn rows_past_due(rows: &[Value], now: f64) -> Vec<Wait> {
    let lift_s = crate::resident::idleassigned::STANDDOWN_LIFT_S;
    let mut out: Vec<Wait> = rows
        .iter()
        .filter_map(|row| {
            if row.as_object().is_some_and(|m| crate::actuator::row_hold_or_drop(m, now, lift_s).is_some()) {
                return None;
            }
            let due = row.get("due").and_then(Value::as_f64)?;
            (due <= now).then(|| Wait {
                kind: Kind::Task,
                what: format!("{} ({})", row.get("id").and_then(Value::as_str).unwrap_or("a row"), row.get("priority").and_then(Value::as_str).unwrap_or("no priority")),
                at: due,
            })
        })
        .collect();
    out.sort_by(|a, b| a.at.total_cmp(&b.at));
    out
}

