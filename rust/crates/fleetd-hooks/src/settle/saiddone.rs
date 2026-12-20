
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Instant;

use fleetd_infra::fs::{open_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{Map, Value};

use crate::effects::ValidatedEffect;
use crate::facts::saiddone::{read_state_doc, seat_file_name, seat_path};

pub mod due;

/// The effect op said_done.ts returns.
pub const RECORD: &str = "saiddone_record";
pub const SWALLOW: &str = "swallow_log";
pub const WHERE: &str = "saiddone.at_stop";

/// The `swallow_log` effect for a fault at `where_`, written once the answer has left ([`swallow`]).
pub fn swallow_effect(where_: &str, exc: &str, msg: &str) -> ValidatedEffect {
    ValidatedEffect {
        op: SWALLOW.to_string(),
        args: Map::from_iter([("where".into(), Value::String(where_.to_string())), ("exc".into(), Value::String(exc.to_string())), ("msg".into(), Value::String(msg.to_string()))]),
    }
}

/// The ledger's shipped byte cap: `said-done.jsonl` keeps its newest whole lines under `saiddone.ledger_max_bytes`,
/// never fewer than [`MIN_LINES`]. 4 MiB holds about seven weeks of the live rate (~85 KB/day) — far past the
/// `saiddone.window_days` fold (7 days) the ledger's one reader needs, so a trim never drops a row still inside the
/// window.
pub const DEFAULT_MAX_BYTES: u64 = 4 << 20;
/// The fewest whole lines a trim keeps: ~8 days at the live ~260 rows/day, over the 7-day `saiddone.window_days` fold.
pub const MIN_LINES: usize = 2048;
/// `saiddone.ledger_max_bytes`: the settings layer's value, else the shipped catalog's, else [`DEFAULT_MAX_BYTES`].
pub fn ledger_max_bytes(settings: &BTreeMap<String, Value>) -> u64 {
    settings
        .get("saiddone.ledger_max_bytes")
        .or_else(|| crate::facts::catalog_default("saiddone.ledger_max_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_BYTES)
}

pub fn record(global_dir: &Path, effect: &ValidatedEffect) {
    record_under(global_dir, effect, ledger_max_bytes(&BTreeMap::new()));
}

/// `record` under an explicit byte cap (the settings layer's `saiddone.ledger_max_bytes`, [`ledger_max_bytes`]).
pub fn record_under(global_dir: &Path, effect: &ValidatedEffect, max_bytes: u64) {
    let settings = crate::facts::load_effective_settings(global_dir);
    record_under_with_settings(global_dir, &settings, effect, max_bytes);
}

/// Like [`record_under`], reusing the caller's already-loaded effective settings instead of re-reading them twice.
pub fn record_under_with_settings(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    effect: &ValidatedEffect,
    max_bytes: u64,
) {
    if let Err((exc, msg)) = write_record(global_dir, &effect.args, max_bytes) { swallow(global_dir, WHERE, exc, &msg); }
    // JOB 6: the turn's record is written; remind any stated promise it now makes due. Fail-open — the tick's own
    // fault is a `saiddone.due` breadcrumb, never the Stop's, and it never holds the turn that already ended.
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.unix_parts().0 as f64);
    let chat_dir = crate::facts::call_chat_dir(&std::collections::BTreeMap::new(), None, settings, global_dir);
    due::tick_with_settings(global_dir, &chat_dir, settings, now);
}

fn write_record(global_dir: &Path, args: &Map<String, Value>, max_bytes: u64) -> Result<(), (&'static str, String)> {
    let bad = |what: &str| ("ValueError", format!("settle.saiddone_record.{what}"));
    let os_err = |e: std::io::Error| ("OSError", e.to_string());
    let seat = args.get("seat").and_then(Value::as_str).ok_or_else(|| bad("seat"))?;
    if !seat_file_name(seat) { return Err(("ValueError", format!("settle.saiddone_record.seat:{seat:?}"))); }
    let rows: Vec<&str> = args.get("rows").and_then(Value::as_array).ok_or_else(|| bad("rows"))?
        .iter().map(|row| row.as_str().filter(|s| !s.is_empty() && !s.contains('\n'))).collect::<Option<_>>().ok_or_else(|| bad("rows"))?;
    let state = args.get("state").filter(|s| s.is_object()).ok_or_else(|| bad("state"))?;
    let dir = global_dir.join(".state");
    std::fs::create_dir_all(&dir).map_err(os_err)?;
    let ledger = dir.join("said-done.jsonl");
    // `ledgerfile.append`: its lock, then one durable append; a row it cannot write is lost, as Python's False is.
    for row in rows { let _ = append_locked(&ledger, format!("{row}\n").as_bytes()); }
    // Gate-2 memory: past the cap the ledger keeps its newest whole lines, under the same lock the appends take.
    let _ = trim_locked(&ledger, max_bytes);
    // `pk.write_json_if_changed`: the same document is left as it is (its inode too).
    if read_state_doc(global_dir, seat).is_some_and(|held| py_eq(&held, state)) { return Ok(()); }
    let path = seat_path(global_dir, seat);
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(os_err)?; }
    let text = pyjson::dumps_indented(&PyJson::from(state), 1);
    replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| ("OSError", e.to_string()))
}

fn append_locked(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let lock = path.with_file_name(format!("{}.lock", path.file_name().and_then(|n| n.to_str()).unwrap_or("ledger")));
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + super::LOCK_WAIT, super::LOCK_STEP)?;
    let mut file = open_no_follow(path, std::fs::OpenOptions::new().create(true).append(true).mode(0o600), true)?;
    file.write_all(bytes)?;
    file.sync_data()
}

/// The ledger's FIFO trim under `<path>.lock`, the lock `append_locked` takes, so an append never lands mid-rewrite.
fn trim_locked(path: &Path, max_bytes: u64) -> std::io::Result<()> {
    let lock = path.with_file_name(format!("{}.lock", path.file_name().and_then(|n| n.to_str()).unwrap_or("ledger")));
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + super::LOCK_WAIT, super::LOCK_STEP)?;
    fleetd_infra::fs::trim_jsonl_tail(path, max_bytes, MIN_LINES).map(|_| ())
}

pub fn swallow(global_dir: &Path, where_: &str, exc: &str, msg: &str) {
    let ts = fleetd_infra::time::UtcTimestamp::now().map_or(0, |t| t.unix_parts().0);
    let doc = PyJson::obj([("exc", PyJson::str(exc)), ("msg", PyJson::Str(cut_marked(msg, 200))), ("ts", PyJson::int(ts)), ("where", PyJson::Str(cut_marked(where_, 120)))]);
    let line = format!("{}\n", pyjson::dumps_spaced(&doc));
    let path = global_dir.join("swallowed.jsonl");
    if let Ok(mut file) = open_no_follow(&path, std::fs::OpenOptions::new().create(true).append(true).mode(0o600), true) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// The `swallow_log` effect's write.
pub fn swallow_logged(global_dir: &Path, effect: &ValidatedEffect) {
    let text = |key: &str| effect.args.get(key).and_then(Value::as_str).unwrap_or("");
    swallow(global_dir, text("where"), text("exc"), text("msg"));
}

/// `pk.cut_marked`: the first `keep` chars, then how many more were cut.
fn cut_marked(text: &str, keep: usize) -> String {
    let total = text.chars().count();
    if total <= keep { return text.to_string(); }
    format!("{} [... +{} chars cut]", text.chars().take(keep).collect::<String>(), total - keep)
}

/// Python's `==` over two parsed documents: an int and a float of the same value are equal.
fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w))),
        _ => a == b,
    }
}
