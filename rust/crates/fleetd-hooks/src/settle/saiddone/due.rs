
use std::path::Path;

use fleetd_bones::work_passes::checks::{apply_saiddone_line, saiddone_due_text, SaidDoneState};
use fleetd_chat::store::{dm_room, ChatStore};
use fleetd_infra::fs::read_no_follow;
use fleetd_infra::json::py_float;
use serde_json::Value;

/// `saiddone.remind_fresh_s`'s shipped default: how old a due row may be and still be delivered.
const FRESH_S_DEFAULT: f64 = 21_600.0;
/// `saiddone.window_days`' shipped default.
const WINDOW_DAYS_DEFAULT: i64 = 7;
/// `saiddone.sentence_chars`' shipped default: the clip on the quoted promise.
const WIDTH_DEFAULT: u64 = 220;
/// The record's read bound, the same the book holds (64 MiB).
const LEDGER_MAX_BYTES: u64 = 64 << 20;
/// The machine sender the row is written from: duty 6's own subsystem sender (fleetd-chat `SUBSYSTEMS`, STATUS class).
const SENDER: &str = "seat-events";

/// One pass of the tick: fold the record at `now` and deliver one keyed line per fresh, unstarted due promise.
/// Returns how many promises were reminded (a row already under its key counts as said, never as a second line).
/// A fault is a breadcrumb in the global dir's `swallowed.jsonl`, never the Stop's: the turn already ended.
pub fn tick(global_dir: &Path, chat_dir: &Path, now: f64) -> usize {
    let ledger = global_dir.join(".state").join("said-done.jsonl");
    if !ledger.is_file() {
        return 0;
    }
    match run(global_dir, chat_dir, &ledger, now) {
        Ok(sent) => sent,
        Err((exc, msg)) => {
            super::swallow(global_dir, "saiddone.due", exc, &msg);
            0
        }
    }
}

fn run(global_dir: &Path, chat_dir: &Path, ledger: &Path, now: f64) -> Result<usize, (&'static str, String)> {
    let settings = crate::facts::load_effective_settings(global_dir);
    let get = |key: &str| settings.get(key);
    let fresh_s = get("saiddone.remind_fresh_s").and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(FRESH_S_DEFAULT);
    let width = get("saiddone.sentence_chars").and_then(Value::as_u64).unwrap_or(WIDTH_DEFAULT) as usize;
    let window_s = get("saiddone.window_days").and_then(Value::as_i64).unwrap_or(WINDOW_DAYS_DEFAULT).max(1) as f64 * 86_400.0;

    let (bytes, _) = read_no_follow(ledger, LEDGER_MAX_BYTES, false).map_err(|e| ("OSError", e.to_string()))?;
    let text = String::from_utf8_lossy(&bytes);
    // The record is append-only: the last line may be half-written by a writer still holding the lock.
    let complete = text.rfind('\n').map_or("", |i| &text[..i]);
    let mut state = SaidDoneState::default();
    for line in complete.lines() {
        apply_saiddone_line(&mut state, line, now, window_s);
    }

    let store = ChatStore::new(chat_dir, global_dir);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| ("OSError", format!("the machine key does not read: {e}")))?;
    let mut sent = 0;
    let mut rows: Vec<&Value> = state.due.values().collect();
    rows.sort_by(|a, b| py_float(a.get("at")).partial_cmp(&py_float(b.get("at"))).unwrap_or(std::cmp::Ordering::Equal));
    for row in rows {
        let Some(seat) = row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let Some(id) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let Some(at) = py_float(row.get("at")).filter(|t| t.is_finite()) else { continue };
        if now - at > fresh_s {
            continue;
        }
        // An act started it: the promise is not owed, however many turns passed.
        if state.seats.get(seat).and_then(|m| m.get(id)).is_some_and(|item| item.started_at.is_some()) {
            continue;
        }
        let turns = row.get("turns").and_then(Value::as_i64).unwrap_or(0);
        let sentence = row.get("sentence").and_then(Value::as_str).unwrap_or("");
        let text = saiddone_due_text(turns, sentence, width);
        let key = format!("said-done/{id}");
        match fleetd_chat::post::machine_row(&store, &dm_room(seat), SENDER, &text, seed.as_ref(), Some(&key)) {
            Ok(_) | Err(fleetd_chat::error::ChatError::KeyReused(_)) => sent += 1,
            Err(e) => {
                super::swallow(global_dir, "saiddone.due", "DeliveryError", &format!("{seat}: {e}"));
            }
        }
    }
    Ok(sent)
}