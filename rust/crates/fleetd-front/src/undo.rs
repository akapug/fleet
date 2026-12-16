//! `fleet undo RECEIPT` (duty 1): the owner's one undo door over three receipt books, ported from gen3's Rust arm
//! (fleet-rebuild a760f49072 rust/crates/fleetd-bin/src/cli_undo.rs) onto gen5's stores: `fleetd/actuator_verbs.py`
//! `serve("undo")`, `fleetd/custody.py` `undo_claim`, `fleetd/custody_adopt.py` `authorized`/`undo`,
//! `fleetd/learn_actuator.py` `LearnActuator.undo`, and `fleetd/bones/actuators.py` `ActuatorEngine.undo`.
//!
//! - `custody:<id>`: the decision answers of `CustodyStore.undo_claim` over gen5's JSON custody store
//!   (`<global>/custody.json`, the same schema gen3's sqlite carried, ported member for member by `fleetd_tasks`
//!   `actuator.rs`): a missing receipt, an owner handoff only its source may cancel, an adoption only its source or
//!   lead may return, and the replay of an undone receipt. Every undo that MOVES custody defers: the move refreshes the
//!   live reading and fences on the `nouns` revisions it folds, and this front binds no live custody reader here, so an
//!   undo without one would restore a lease on stale facts.
//! - `learn:<n>`: `fleetd_actuators::slice::undo`, the durable owner-actuator receipt (the same store `fleet seat learn
//!   slice` and the Stop hook's slice write), answered in gen3's statuses.
//! - anything else: a receipt in `<state_root>/actuators.sqlite` (gen3's `ActuatorEngine`). gen5 ships no actuator engine
//!   -- nothing writes that store or its `noun_revisions` -- so a present receipt answers a named deferral, and an absent
//!   one answers gen3's `unknown/receipt_missing`, never a guessed undo.
//!
//! The caller must own the receipt (its `agent_id`/source names them) or hold `identity.add`, as gen3's
//! `undo_authorized` does.

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::text::repr;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

/// actuator_verbs.py `USAGE["undo"]`.
pub const USAGE: &str = "usage: fleet undo RECEIPT";
/// actuator_verbs.py `undo_authorized` admin capability.
const ADMIN_CAP: &str = "identity.add";
/// Actuator engine sqlite filename under `state_root`.
const ACTUATORS: &str = "actuators.sqlite";
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// gen3 `json_outcome`: the engine's three-field answer, one compact sorted JSON line.
fn json_outcome(status: &str, reason: &str, receipt_id: Option<&str>, rc: i32) -> CliAnswer {
    let doc = json!({
        "status": status,
        "reason": reason,
        "receipt_id": receipt_id.map(Value::from).unwrap_or(Value::Null),
    });
    CliAnswer::out(rc, vec![fleetd_infra::pyjson::dumps_value(&doc, None, true)])
}

/// gen3 `custody_answer`: the custody store's answer; UNKNOWN/FAIL/refused fail with rc 1.
fn custody_answer(state: &str, why: Option<&str>, extra: Vec<(&str, Value)>) -> CliAnswer {
    let mut doc = Map::new();
    doc.insert("state".into(), Value::from(state));
    if let Some(why) = why {
        doc.insert("why".into(), Value::from(why));
    }
    for (key, value) in extra {
        doc.insert(key.into(), value);
    }
    let failed = matches!(state.to_ascii_lowercase().as_str(), "unknown" | "fail" | "refused");
    CliAnswer::out(if failed { 1 } else { 0 }, vec![fleetd_infra::pyjson::dumps_value(&Value::Object(doc), None, true)])
}

/// The custody store's path: `<global>/<custody.store_file>`, its name from duty 8's settings, `custody.json` default.
fn custody_path(global: &Path) -> String {
    fleetd_tasks::settings::Settings::load(global)
        .map(|st| st.custody_store_file)
        .unwrap_or_else(|_| "custody.json".to_owned())
}

/// `custody.py` `adopt_authorized` -> `custody_adopt.authorized`: a receipt's `source` or `lead` is the caller.
fn is_adopt_authorized(payload: &Map<String, Value>, caller: &str) -> bool {
    if caller.is_empty() || payload.get("action").and_then(Value::as_str) != Some("adopt") {
        return false;
    }
    let caller_lc = caller.to_lowercase();
    ["source", "lead"].iter().any(|key| {
        payload
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.to_lowercase() == caller_lc)
    })
}

/// One custody receipt as the store holds it: its `state` and parsed `payload`.
type CustodyReceipt = (String, Map<String, Value>);

fn custody_receipt(global: &Path, rid: &str) -> Result<Option<CustodyReceipt>, String> {
    let path = global.join(custody_path(global));
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let doc = fleetd_infra::json::decode::<Value>(&bytes).map_err(|e| e.to_string())?;
    let Some(rec) = doc.get("receipts").and_then(|r| r.get(rid)) else {
        return Ok(None);
    };
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("").to_owned();
    match rec.get("payload") {
        Some(Value::String(raw)) => match fleetd_infra::json::decode::<Value>(raw.as_bytes()) {
            Ok(Value::Object(payload)) => Ok(Some((state, payload))),
            _ => Err(format!("receipt {rid} payload is not an object")),
        },
        Some(Value::Object(payload)) => Ok(Some((state, payload.clone()))),
        Some(_) => Err(format!("receipt {rid} payload is not an object")),
        None => Err(format!("receipt {rid} payload is not an object")),
    }
}

/// Whether the adoption door authorizes `caller` for the receipt's payload (checked before the ownership gate, as
/// gen3 `check_custody_adopt_auth` does).
fn custody_adopt_authorized(global: &Path, rid: &str, caller: &str) -> Result<bool, String> {
    Ok(custody_receipt(global, rid)?
        .map(|(_, payload)| is_adopt_authorized(&payload, caller))
        .unwrap_or(false))
}

/// `custody.py` `CustodyStore.undo_claim(rid, by=caller)`, the answers that write nothing. A moving undo defers.
fn undo_custody(global: &Path, rid: &str, caller: &str) -> CliAnswer {
    let receipt = match custody_receipt(global, rid) {
        Ok(Some(receipt)) => receipt,
        Ok(None) => return custody_answer("UNKNOWN", Some("receipt unread"), Vec::new()),
        Err(e) => return custody_answer("UNKNOWN", Some(&e), Vec::new()),
    };
    let (state, payload) = receipt;
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    if action == "owner_handoff" && payload.get("source").and_then(Value::as_str) != Some(caller) {
        return custody_answer("FAIL", Some("only the original owner may cancel an uncommitted owner handoff"), Vec::new());
    }
    // custody_adopt.undo checks the caller before the replay, an admin included.
    if action == "adopt" && !is_adopt_authorized(&payload, caller) {
        return custody_answer("FAIL", Some("only the previous owner or project lead may return this adoption"), Vec::new());
    }
    if state == "undone" {
        return custody_answer(
            "undone",
            None,
            vec![("receipt_id", Value::from(rid)), ("replay", Value::Bool(true))],
        );
    }
    // custody.py `recover_force(receipt_id, undo=True)`: a force or owner_handoff receipt without a native commit
    // witness is refused with UNKNOWN and never allowed to undo against an empty post-state.
    if matches!(action, "force" | "owner_handoff") {
        let has_native = fleetd_infra::json::truthy_opt(payload.get("native"));
        if !has_native {
            return custody_answer("UNKNOWN", Some("no native commit witness reader; use native handoff"), Vec::new());
        }
    }
    // custody_adopt.py `undo`: only active native move states can be returned.
    if action == "adopt" && !matches!(state.as_str(), "acted" | "adopt-prepared" | "adopt-returning") {
        return custody_answer("FAIL", Some("adoption is not an active native move"), Vec::new());
    }
    crate::sessioncat::defer("undo", "cli.run.undo.custody")
}

/// `learn_actuator.py` `LearnActuator.undo(int(rid))` on `<global>/.state/owner-actuators.sqlite`: gen5's one port of
/// the store ([`fleetd_actuators::slice::undo`]), answered in gen3's statuses and exit codes.
fn undo_learn(global: &Path, raw_id: &str) -> CliAnswer {
    let Ok(rid) = raw_id.trim().parse::<i64>() else {
        return CliAnswer::refuse(1, format!("invalid literal for int() with base 10: {}", repr(raw_id)));
    };
    let doc = match fleetd_actuators::slice::undo(global, rid) {
        Ok(doc) => doc,
        Err((_, why)) => return CliAnswer::refuse(1, why),
    };
    let status = doc.get("status").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let rc = if matches!(status.as_str(), "unknown" | "refused" | "fail") { 1 } else { 0 };
    CliAnswer::out(rc, vec![fleetd_infra::pyjson::dumps_value(&doc, None, true)])
}

/// The actuator engine store's `agent_id` for a receipt, read-only: `Ok(None)` when the store or the receipt is absent.
fn engine_receipt_owner(state_root: &Path, receipt: &str) -> Result<Option<String>, String> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    let path = state_root.join(ACTUATORS);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    let file = match fleetd_infra::fs::open_no_follow(&path, &mut options, true) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA query_only=ON").map_err(|e| e.to_string())?;
    let row: Option<String> = conn
        .query_row("SELECT agent_id FROM receipts WHERE receipt_id=?1", [receipt], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(row)
}

/// The capability set the caller's attested row holds (the front nets the live deny policy in before any handler).
fn caller_caps(caller: Option<&Value>) -> BTreeSet<String> {
    caller
        .and_then(|c| c.get("capabilities"))
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// `fleet undo ...`: `args` the words after the verb; `caller` the proved identity row.
pub fn serve(global: &Path, state_root: &Path, caller: Option<&Value>, args: &[String]) -> CliAnswer {
    if fleetd_infra::argv::asks_help(args) {
        return CliAnswer::out(0, vec![USAGE.to_string()]);
    }
    let stripped: Vec<&str> = args.iter().map(String::as_str).filter(|a| *a != "--json").collect();
    if stripped.len() != 1 {
        return CliAnswer::refuse(2, USAGE.to_string());
    }
    let receipt = stripped[0];
    let caller_name = caller.and_then(|c| c.get("name")).and_then(Value::as_str).unwrap_or("");
    if caller_name.is_empty() {
        return CliAnswer::refuse(1, "fleet undo: receipt belongs to another agent".to_string());
    }
    let has_admin = caller_caps(caller).contains(ADMIN_CAP);

    if let Some(cid) = receipt.strip_prefix("custody:") {
        let adoption_owner = match custody_adopt_authorized(global, cid, caller_name) {
            Ok(v) => v,
            Err(e) => return CliAnswer::refuse(1, format!("fleet undo: the receipt store did not read: {e}")),
        };
        if !adoption_owner && !has_admin {
            return CliAnswer::refuse(1, "fleet undo: receipt belongs to another agent".to_string());
        }
        return undo_custody(global, cid, caller_name);
    }

    let owned = if has_admin {
        true
    } else {
        match engine_receipt_owner(state_root, receipt) {
            Ok(Some(agent)) => agent == caller_name,
            Ok(None) => false,
            Err(e) => return CliAnswer::refuse(1, format!("fleet undo: the receipt store did not read: {e}")),
        }
    };
    if !owned {
        return CliAnswer::refuse(1, "fleet undo: receipt belongs to another agent".to_string());
    }

    if let Some(lid) = receipt.strip_prefix("learn:") {
        return undo_learn(global, lid);
    }

    match engine_receipt_owner(state_root, receipt) {
        Ok(None) => json_outcome("unknown", "receipt_missing", None, 1),
        Ok(Some(_)) => crate::sessioncat::defer("undo", "cli.run.undo.engine"),
        Err(e) => CliAnswer::refuse(1, e),
    }
}

/// Whether `fleet undo` writes: a receipt undo writes its store; a usage answer writes nothing.
pub fn writes(args: &[&str]) -> bool {
    !fleetd_infra::argv::asks_help(args) && args.iter().filter(|a| **a != "--json").count() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    fn dir(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("fleetd-undo-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn who(name: &str, caps: &[&str]) -> Value {
        json!({"name": name, "capabilities": caps})
    }

    #[test]
    fn help_and_usage_refusals_are_native() {
        let d = dir("usage");
        for argv in ["-h", "--help", "--json -h", "r1 --help"] {
            assert_eq!(serve(&d, &d, None, &words(argv)).rc, 0, "{argv}");
        }
        for argv in ["", "--json", "a b", "--json a b"] {
            assert_eq!(serve(&d, &d, None, &words(argv)).rc, 2, "{argv}");
            assert_eq!(serve(&d, &d, None, &words(argv)).notes, vec![USAGE.to_string()], "{argv}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn json_outcome_is_one_sorted_compact_line() {
        let a = json_outcome("unknown", "receipt_missing", None, 1);
        assert_eq!(a.rc, 1);
        assert_eq!(a.lines, vec![r#"{"reason": "receipt_missing", "receipt_id": null, "status": "unknown"}"#]);
        let b = json_outcome("ok", "already_undone", Some("r-1"), 0);
        assert_eq!(b.rc, 0);
        assert_eq!(b.lines, vec![r#"{"reason": "already_undone", "receipt_id": "r-1", "status": "ok"}"#]);
    }

    #[test]
    fn admin_missing_receipts_answer_natively_without_a_deferral() {
        let d = dir("admin");
        let admin = who("admin", &[ADMIN_CAP]);
        for receipt in ["rcpt-of-another", "custody:c-1", "learn:99"] {
            let a = serve(&d, &d, Some(&admin), &words(receipt));
            assert_eq!(a.rc, 1, "{receipt}: {:?}", a);
            assert!(!a.notes.iter().any(|n| n.contains("not served natively")), "{receipt}: {:?}", a.notes);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_receipt_naming_another_agent_is_refused() {
        let d = dir("other");
        let seat = who("seat-a", &["events.append"]);
        let a = serve(&d, &d, Some(&seat), &words("rcpt-of-another"));
        assert_eq!(a.rc, 1);
        assert_eq!(a.notes, vec!["fleet undo: receipt belongs to another agent".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_custody_receipt_answers_its_decision_natively() {
        let d = dir("custody");
        std::fs::write(
            d.join("custody.json"),
            json!({"receipts": {"c-9": {"state": "undone", "payload": {"action": "claim"}}}}).to_string(),
        )
        .unwrap();
        let admin = who("admin", &[ADMIN_CAP]);
        let a = serve(&d, &d, Some(&admin), &words("custody:c-9"));
        assert_eq!(a.rc, 0);
        assert_eq!(a.lines, vec![r#"{"receipt_id": "c-9", "replay": true, "state": "undone"}"#]);
        // An owner handoff cancelled by anyone but its source is a FAIL before the replay.
        std::fs::write(
            d.join("custody.json"),
            json!({"receipts": {"c-8": {"state": "acted", "payload": {"action": "owner_handoff", "source": "seat-b"}}}})
                .to_string(),
        )
        .unwrap();
        let a = serve(&d, &d, Some(&admin), &words("custody:c-8"));
        assert_eq!(a.rc, 1);
        assert!(a.lines[0].contains("only the original owner may cancel"), "{:?}", a.lines);
        let _ = std::fs::remove_dir_all(&d);
    }
}
