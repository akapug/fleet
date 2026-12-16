//! The wake plane's offered rings, kept on disk until `chat.rung` confirms them (owner feature ask, PLAN.md "Owner feature
//! asks for gen5": a wake "advances a per-seat cursor only after the seat's next turn consumes it").
//!
//! THE CLASS. `chat.wait` offers a ring (the rows it found, at the exact positions `chat.rung` advances the seat's wake cursor
//! to) and the client confirms it once it printed the rows. The plane held its rings in memory only, so a front restart
//! between the offer and the confirmation lost the ring: `chat.rung` moved nothing and the next wait offered the consumed
//! rows again (lane/gen5-d9-chat-unified-1207 65684f2662 built a second, per-seat cursor beside the wake cursors for it;
//! rescue-1210 left it unported). gen3 kept its offers in the seat's doorbell file, so "a repeat after a restart finds
//! nothing to move" (fleetd/chatread/wake.py:1554 `rung`).
//!
//! THE CURE. Each offered ring is also written to `<state root>/.state/wake-rings/<seat key>.json` before the wait answers,
//! and removed when it is rung. A ring the plane no longer holds (the front restarted) is read back from there, so it
//! moves the seat's own wake cursors exactly as it would have, once. Nothing here is a cursor: the wake cursors stay the
//! one position record. A record that will not write or read degrades to the old behaviour (the rows ring again: a
//! duplicate, never a loss). `chat.wait.persistent_cursor` false is the rollback: nothing is written or read.

use crate::store::{seat_key, ChatStore};
use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Mutex;

/// The setting that turns the kept rings on (shipped on; false is the rollback).
pub(crate) const SETTING: &str = "chat.wait.persistent_cursor";

/// One read-modify-write of a seat's ring file at a time: the front is the file's one writer.
static IO: Mutex<()> = Mutex::new(());

fn path(store: &ChatStore, seat: &str) -> PathBuf {
    store.global_dir.join(".state").join("wake-rings").join(format!("{}.json", seat_key(seat)))
}

fn on(store: &ChatStore) -> bool {
    store.settings().flag(SETTING)
}

/// The seat's kept rings, `{ring id: ring}`; a missing or unreadable file holds none.
fn read(path: &std::path::Path) -> Map<String, Value> {
    read_regular(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("rings").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

fn write(path: &std::path::Path, rings: &Map<String, Value>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        create_private_dirs(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut body = serde_json::to_vec(&json!({"v": 1, "rings": rings})).map_err(|e| e.to_string())?;
    body.push(b'\n');
    replace_atomic(path, &body, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e:?}", path.display()))
}

fn at(ring: &Value) -> u64 {
    ring.get("at").and_then(Value::as_u64).unwrap_or(0)
}

/// Keep `ring` (its JSON form, `wait::PendingRing::kept`) under `id` for `seat`, at most `max` rings, the oldest dropped.
pub(crate) fn keep(store: &ChatStore, seat: &str, id: &str, mut ring: Value, max: usize) {
    if !on(store) {
        return;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    if let Some(m) = ring.as_object_mut() {
        m.insert("at".into(), json!(now));
    }
    let path = path(store, seat);
    let _io = IO.lock().unwrap_or_else(|e| e.into_inner());
    let mut rings = read(&path);
    rings.insert(id.to_owned(), ring);
    while rings.len() > max.max(1) {
        let Some(oldest) = rings.iter().min_by_key(|(_, r)| at(r)).map(|(k, _)| k.clone()) else { break };
        rings.remove(&oldest);
    }
    if let Err(e) = write(&path, &rings) {
        eprintln!("fleetd: chat.wait: degraded: ring {id} of {seat} was not kept on disk ({e}); a restart before its chat.rung rings its rows again");
    }
}

/// Take ring `id` out of `seat`'s kept rings: its JSON form when it was kept, once.
pub(crate) fn take(store: &ChatStore, seat: &str, id: &str) -> Option<Value> {
    if !on(store) {
        return None;
    }
    let path = path(store, seat);
    let _io = IO.lock().unwrap_or_else(|e| e.into_inner());
    let mut rings = read(&path);
    let ring = rings.remove(id)?;
    if let Err(e) = write(&path, &rings) {
        eprintln!("fleetd: chat.rung: degraded: ring {id} of {seat} stays on disk ({e}); its positions are already rung");
    }
    Some(ring)
}
