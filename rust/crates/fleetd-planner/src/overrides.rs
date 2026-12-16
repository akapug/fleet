//! `fleet q overrides` (gen3 fleetd/queue_pull.py `mount_overrides`: `OverrideSource`, `overrides_init`, `overrides_apply`):
//! the forced moves past a missing proof, counted per act they overrode (`displaced_action`) and per door, with the last
//! 50 moves, as gen3's one JSON line (`json.dumps(state, sort_keys=True, default=str)`).
//!
//! The record is gen3's: custody's `overrides` table in `<state root>/custody.sqlite` (fleetd/custody.py `_override` writes it;
//! gen5's custody port, fleetd-tasks actuator.rs, deliberately has no force door, so it writes none). gen3's projection is a
//! function of that record: its source re-reads it from the first row on every start. This reads it the same way, every
//! row in id order, read-only. A record that is not there holds no forced move (gen3's open creates it empty). A record
//! that is there and does not read answers rc 1 naming why, never the empty fold, which gen3 would have printed beside a
//! source `why` only `fleet q sources` shows.

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::dumps_value;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::path::Path;

/// gen3 `overrides_apply`'s `kept`.
const KEPT: usize = 50;

/// The custody record's file, beneath the state root gen3's composition opens it under (fleetd/compose.py).
pub const RECORD: &str = "custody.sqlite";

/// `fleet q overrides`: gen3's projection line over `db`; its words after the name are ignored, as gen3's query ignores them.
pub fn serve(db: Option<&Path>) -> CliAnswer {
    let Some(db) = db else {
        return CliAnswer::refuse(1, "fleet q overrides: no custody record is bound on this front; nothing was read".into());
    };
    match rows(db) {
        Ok(rows) => CliAnswer::out(0, vec![dumps_value(&fold(rows), None, true)]),
        Err(why) => CliAnswer::refuse(1, format!("fleet q overrides: the custody record {} did not read ({why}); nothing was counted", db.display())),
    }
}

/// Every forced move, oldest first, each row's columns but `active` (gen3 `OverrideSource.poll`'s event data).
fn rows(db: &Path) -> Result<Vec<Map<String, Value>>, String> {
    match std::fs::symlink_metadata(db) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
        Ok(m) if !m.file_type().is_file() => return Err("not a regular file".into()),
        Ok(_) => {}
    }
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(10)).map_err(|e| e.to_string())?;
    let has = conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='overrides'", [], |r| r.get::<_, i64>(0))
        .map_err(|e| e.to_string())?;
    if has == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare("SELECT * FROM overrides ORDER BY id").map_err(|e| e.to_string())?;
    let names: Vec<String> = stmt.column_names().into_iter().map(str::to_owned).collect();
    let mut out = Vec::new();
    let mut q = stmt.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = q.next().map_err(|e| e.to_string())? {
        let mut doc = Map::new();
        for (i, name) in names.iter().enumerate().filter(|(_, n)| *n != "active") {
            let v = match row.get_ref(i).map_err(|e| e.to_string())? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(f) => json!(f),
                ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
                ValueRef::Blob(b) => Value::String(format!("b'{}'", String::from_utf8_lossy(b))),
            };
            doc.insert(name.clone(), v);
        }
        out.push(doc);
    }
    Ok(out)
}

/// gen3 `overrides_init` then `overrides_apply` per row: `by_actuator` keyed by `str(displaced_action)` (`None` for a move
/// that displaced no automatic act), `by_door`, and the last `KEPT` rows with their `at`.
fn fold(rows: Vec<Map<String, Value>>) -> Value {
    let (mut by_actuator, mut by_door) = (Map::new(), Map::new());
    let bump = |m: &mut Map<String, Value>, k: String| {
        let n = m.get(&k).and_then(Value::as_u64).unwrap_or(0);
        m.insert(k, json!(n + 1));
    };
    let count = rows.len();
    let mut recent = Vec::new();
    for (i, row) in rows.into_iter().enumerate() {
        bump(&mut by_actuator, match row.get("displaced_action") {
            Some(Value::String(s)) => s.clone(),
            None | Some(Value::Null) => "None".to_owned(),
            Some(other) => other.to_string(),
        });
        bump(&mut by_door, match row.get("door") {
            Some(Value::String(s)) => s.clone(),
            None | Some(Value::Null) => "null".to_owned(),
            Some(other) => other.to_string(),
        });
        if i + KEPT >= count {
            recent.push(Value::Object(row));
        }
    }
    json!({"by_actuator": by_actuator, "by_door": by_door, "recent": recent})
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn rows_refuses_dangling_or_live_symlink_instead_of_failing_open() {
        let dir = std::env::temp_dir().join(format!("g5-w3-overrides-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let dangling = dir.join("dangling.sqlite");
        std::os::unix::fs::symlink(dir.join("missing.sqlite"), &dangling).unwrap();
        assert!(rows(&dangling).is_err(), "dangling symlink must fail closed, not return empty Ok");

        let real = dir.join("real.sqlite");
        let conn = Connection::open(&real).unwrap();
        drop(conn);
        let live_link = dir.join("live.sqlite");
        std::os::unix::fs::symlink(&real, &live_link).unwrap();
        assert!(rows(&live_link).is_err(), "symlink to db must be refused");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
