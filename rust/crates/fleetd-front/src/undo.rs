
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::text::repr;
use fleetd_tasks::Tasks;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// actuator_verbs.py `USAGE["undo"]`. The first line is byte for byte what every reader expects; the rest says what the
/// call does, what a receipt is and where the ready command is found, and shows one that can be typed.
pub const USAGE: &str = concat!(
    "usage: fleet undo RECEIPT\n",
    "Takes one act back by its receipt. A custody: receipt is the id a claim or handoff acted under; a learn: receipt is the id an owner-actuator slice write made. fleet digest hands out the ready fleet undo custody:<id> and fleet undo learn:<id> commands; newer work on the row or the noun refuses the undo.\n",
    "example: fleet undo custody:3f2a",
);
/// actuator_verbs.py `undo_authorized` admin capability.
const ADMIN_CAP: &str = "identity.add";
/// Actuator engine sqlite filename under `state_root`.
const ACTUATORS: &str = "actuators.sqlite";
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

fn json_outcome(status: &str, reason: &str, receipt_id: Option<&str>, rc: i32) -> CliAnswer {
    let doc = json!({
        "status": status,
        "reason": reason,
        "receipt_id": receipt_id.map(Value::from).unwrap_or(Value::Null),
    });
    CliAnswer::out(rc, vec![fleetd_infra::pyjson::dumps_value(&doc, None, true)])
}

fn undo_custody(tasks: &Tasks, rid: &str, caller: &str) -> CliAnswer {
    let doc = tasks.undo_claim(rid, caller);
    let state = doc["state"].as_str().unwrap_or("unknown").to_ascii_lowercase();
    let failed = matches!(state.as_str(), "unknown" | "fail" | "refused");
    CliAnswer::out(if failed { 1 } else { 0 }, vec![fleetd_infra::pyjson::dumps_value(&doc, None, true)])
}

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
pub fn serve(global: &Path, state_root: &Path, tasks: &Tasks, caller: Option<&Value>, args: &[String]) -> CliAnswer {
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
        let adoption_owner = match tasks.may_return_adoption(cid, caller_name) {
            Ok(v) => v,
            Err(e) => return CliAnswer::refuse(1, format!("fleet undo: the receipt store did not read: {e}")),
        };
        if !adoption_owner && !has_admin {
            return CliAnswer::refuse(1, "fleet undo: receipt belongs to another agent".to_string());
        }
        return undo_custody(tasks, cid, caller_name);
    }

    let owned = if has_admin {
        true
    } else {
        match engine_receipt_owner(state_root, receipt) {
            Ok(Some(agent)) => fleetd_seats::record::same_seat_name(global, state_root, &agent, caller_name),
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
        Ok(Some(_)) => fleetd_seats::sessions_catalog::defer("undo", "cli.run.undo.engine"),
        Err(e) => CliAnswer::refuse(1, e),
    }
}

/// `fleet undo` as the front composes it: duty 1's verb over duty 8's custody owner, the same one every claim is made
/// through, never a second copy of its store or its task folds.
pub struct Undo {
    global: PathBuf,
    state_root: PathBuf,
    tasks: Arc<Tasks>,
}

impl Undo {
    pub fn new(global: &Path, state_root: &Path, tasks: Arc<Tasks>) -> Undo {
        Undo { global: global.to_path_buf(), state_root: state_root.to_path_buf(), tasks }
    }
}

fn words_write(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    writes(&words.iter().skip(1).map(String::as_str).collect::<Vec<_>>())
}

impl Duty for Undo {
    fn number(&self) -> u8 {
        1
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &["undo"]
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(words_write as Writes)
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let words = call.words();
        Ok(serve(&self.global, &self.state_root, &self.tasks, call.caller, words.get(1..).unwrap_or_default()).to_value())
    }
}

/// Whether `fleet undo` writes: a receipt undo writes its store; a usage answer writes nothing.
fn writes(args: &[&str]) -> bool {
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

    fn ask(d: &Path, caller: Option<&Value>, argv: &str) -> CliAnswer {
        let tasks = Tasks::open(d).with_custody_domain(d, &d.join("chat"));
        serve(d, d, &tasks, caller, &words(argv))
    }

    fn who(name: &str, caps: &[&str]) -> Value {
        json!({"name": name, "capabilities": caps})
    }

    #[test]
    fn help_and_usage_refusals_are_native() {
        let d = dir("usage");
        for argv in ["-h", "--help", "--json -h", "r1 --help"] {
            assert_eq!(ask(&d, None, argv).rc, 0, "{argv}");
        }
        for argv in ["", "--json", "a b", "--json a b"] {
            assert_eq!(ask(&d, None, argv).rc, 2, "{argv}");
            assert_eq!(ask(&d, None, argv).notes, vec![USAGE.to_string()], "{argv}");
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
            let a = ask(&d, Some(&admin), receipt);
            assert_eq!(a.rc, 1, "{receipt}: {:?}", a);
            assert!(!a.notes.iter().any(|n| n.contains("not served natively")), "{receipt}: {:?}", a.notes);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_receipt_naming_another_agent_is_refused() {
        let d = dir("other");
        let seat = who("seat-a", &["events.append"]);
        let a = ask(&d, Some(&seat), "rcpt-of-another");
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
        let a = ask(&d, Some(&admin), "custody:c-9");
        assert_eq!(a.rc, 0);
        assert_eq!(a.lines, vec![r#"{"receipt_id": "c-9", "replay": true, "state": "undone", "why": null}"#]);
        // An owner handoff cancelled by anyone but its source is a FAIL before the replay.
        std::fs::write(
            d.join("custody.json"),
            json!({"receipts": {"c-8": {"state": "acted", "payload": {"action": "owner_handoff", "source": "seat-b"}}}})
                .to_string(),
        )
        .unwrap();
        let a = ask(&d, Some(&admin), "custody:c-8");
        assert_eq!(a.rc, 1);
        assert!(a.lines[0].contains("only the original owner may cancel"), "{:?}", a.lines);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn renamed_agent_can_undo_receipt_recorded_under_old_name() {
        let d = dir("renamed-undo");
        std::fs::create_dir_all(d.join(".state")).unwrap();
        std::fs::write(
            d.join(".state/actors.json"),
            r#"{"by_name":{"old-undo":"a1"},"actors":{"a1":{"canonical_name":"new-undo"}}}"#,
        ).unwrap();
        let conn = rusqlite::Connection::open(d.join(ACTUATORS)).unwrap();
        conn.execute_batch(
            "CREATE TABLE receipts (receipt_id TEXT PRIMARY KEY, agent_id TEXT); \
             INSERT INTO receipts (receipt_id, agent_id) VALUES ('r-old', 'old-undo');",
        ).unwrap();
        drop(conn);
        let seat = who("new-undo", &["events.append"]);
        let a = ask(&d, Some(&seat), "r-old");
        let _ = std::fs::remove_dir_all(&d);
        assert!(
            !a.notes.iter().any(|n| n.contains("receipt belongs to another agent")),
            "renamed agent was refused its own receipt: {a:?}"
        );
    }
}

#[cfg(test)]
mod help {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_undo_says_where_a_receipt_comes_from() {
        for (page, first, example) in [
            (USAGE, "usage: fleet undo RECEIPT", "example: fleet undo custody:"),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
