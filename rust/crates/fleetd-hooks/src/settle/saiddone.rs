//! said-done at a Stop that lets the turn end (gen3 rust/crates/fleetd-hooks/src/saiddone.rs at 53b388d0, the hosted
//! fleetd/bones/saiddone.py `at_stop`). The hosted rule rules/said_done.ts is a settle pack, never a rung: the chain
//! dispatches it explicitly for an allowed Stop (crate::chains, `SETTLE_PACKS`), and its one `saiddone_record` effect
//! rides the answer's settlement. Once the answer has left, settlement writes it ([`record`]): each row appended to
//! `<global>/.state/said-done.jsonl` under its ledger lock, then the seat's state to `<global>/.state/said-done/<seat>.json`
//! when it differs. No pattern is matched here: every pattern is the rule's.
//!
//! As in gen3, nothing here ever holds a Stop: a fault of the rule, or a write that fails, is one breadcrumb row in
//! `<global>/swallowed.jsonl` (gen3 fleetd/hooks/record.py `swallow`), the `swallow_log` effect, and the record is lost.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Instant;

use fleetd_infra::fs::{open_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{Map, Value};

use crate::effects::ValidatedEffect;
use crate::facts::saiddone::{read_state_doc, seat_file_name, seat_path};

/// The effect op said_done.ts returns.
pub const RECORD: &str = "saiddone_record";
/// The breadcrumb op (gen3 `record.swallow`).
pub const SWALLOW: &str = "swallow_log";
/// Where a said-done fault is filed (gen3 saiddone.rs `WHERE`).
pub const WHERE: &str = "saiddone.at_stop";

/// The `swallow_log` effect for a fault at `where_`, written once the answer has left ([`swallow`]).
pub fn swallow_effect(where_: &str, exc: &str, msg: &str) -> ValidatedEffect {
    ValidatedEffect {
        op: SWALLOW.to_string(),
        args: Map::from_iter([("where".into(), Value::String(where_.to_string())), ("exc".into(), Value::String(exc.to_string())), ("msg".into(), Value::String(msg.to_string()))]),
    }
}

/// `saiddone_record`, fail-open as gen3's `apply_record`: a fault is one breadcrumb and the Stop goes on.
pub fn record(global_dir: &Path, effect: &ValidatedEffect) {
    if let Err((exc, msg)) = write_record(global_dir, &effect.args) { swallow(global_dir, WHERE, exc, &msg); }
}

fn write_record(global_dir: &Path, args: &Map<String, Value>) -> Result<(), (&'static str, String)> {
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
    // `pk.write_json_if_changed`: the same document is left as it is (its inode too).
    if read_state_doc(global_dir, seat).is_some_and(|held| py_eq(&held, state)) { return Ok(()); }
    let path = seat_path(global_dir, seat);
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(os_err)?; }
    let text = pyjson::dumps_indented(&PyJson::from(state), 1);
    replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| ("OSError", e.to_string()))
}

/// One append under `<path>.lock` (gen3 fleetd-tasks `native::lock`, 1 s), the final component never a link.
fn append_locked(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let lock = path.with_file_name(format!("{}.lock", path.file_name().and_then(|n| n.to_str()).unwrap_or("ledger")));
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + super::LOCK_WAIT, super::LOCK_STEP)?;
    let mut file = open_no_follow(path, std::fs::OpenOptions::new().create(true).append(true).mode(0o600), true)?;
    file.write_all(bytes)?;
    file.sync_data()
}

/// gen3 `record.swallow`: `{"exc", "msg", "ts", "where"}` sorted, `where` cut at 120 and `msg` at 200 chars, saying so.
/// Never fails: a breadcrumb that cannot be written is gone.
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
