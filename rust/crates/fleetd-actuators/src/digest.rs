//! Duty 14 `fleet digest [--json]`: the lead's pull of durable records (gen3
//! `fleetd/actuator_verbs.py` `serve("digest")` and `rust/crates/fleetd-bin/src/cli_digest.rs`).
//!
//! Read-only (`writes` is always false; never marks actuator rows read and never creates absent
//! stores). Answers a single sorted-key Python-default JSON line with six top-level keys:
//! - `actuators`: newest 100 `actuator_ledger` rows for the caller in `<state_root>/actuators.sqlite`,
//!   with `data` decoded from JSON;
//! - `custody`: newest 30 custody receipts from duty 8's bound custody digest (each item enriched with
//!   `undo: "fleet undo custody:<id>"`);
//! - `learned`: non-null `nouns` rows from `<global>/.state/owner-actuators.sqlite`, each with its
//!   newest receipt's `undo: "fleet undo learn:<id>"`;
//! - `goal`: bound goal summary (`goal_part`), or gen3's unmounted UNKNOWN answer when no resident
//!   goal loop is mounted;
//! - `recovery` and `obligations`: gen3's unmounted UNKNOWN answer (`no recovery oversight is mounted`).

use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::pyjson::{self, PyJson};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Gen3 `fleetd/actuator_verbs.py` `USAGE["digest"]`.
pub const USAGE: &str =
    "usage: fleet digest [--json]   (actuator receipts, custody items, and the durable red-fixer/overdue obligation record)";

const VERBS: [&str; 2] = ["digest", "actuators"];
const ACTUATORS_DB: &str = "actuators.sqlite";
const LEARNED_DB: &str = ".state/owner-actuators.sqlite";
const LEDGER_LIMIT: i64 = 100;
const CUSTODY_LIMIT: usize = 30;

/// Bound custody digest callback (duty 8 `Tasks::custody_digest(limit)`).
pub type CustodyReader = Arc<dyn Fn(usize) -> Value + Send + Sync>;
/// Bound goal summary callback (`None` when no resident goal loop is mounted).
#[cfg(test)]
type GoalReader = Arc<dyn Fn() -> Option<Value> + Send + Sync>;

/// Duty 14 `fleet digest` handler.
pub struct Digest {
    global: PathBuf,
    state_root: PathBuf,
    custody: Option<CustodyReader>,
    #[cfg(test)]
    goal: Option<GoalReader>,
}

impl Digest {
    pub fn new(global: &Path, state_root: &Path) -> Self {
        Self {
            global: global.to_owned(),
            state_root: state_root.to_owned(),
            custody: None,
            #[cfg(test)]
            goal: None,
        }
    }

    pub fn with_custody(mut self, custody: CustodyReader) -> Self {
        self.custody = Some(custody);
        self
    }

    #[cfg(test)]
    fn with_goal(mut self, goal: GoalReader) -> Self {
        self.goal = Some(goal);
        self
    }

    pub fn serve(&self, caller: &str, args: &[String]) -> CliAnswer {
        if asks_help(args) {
            return CliAnswer::out(0, vec![USAGE.to_owned()]);
        }
        if args.iter().any(|a| a != "--json") {
            return CliAnswer::refuse(2, USAGE.to_owned());
        }
        match self.build_doc(caller) {
            Ok(doc) => CliAnswer::out(0, vec![pyjson::dumps_spaced(&PyJson::from(&doc))]),
            Err(why) => CliAnswer::refuse(1, format!("fleet digest: a store did not read: {why}")),
        }
    }

    fn build_doc(&self, caller: &str) -> Result<Value, String> {
        let actuators = actuator_rows(&self.state_root, caller)?;
        let custody = custody_part(self.custody.as_ref());
        let learned = learned_part(&self.global)?;
        #[cfg(test)]
        let goal = match self.goal.as_ref().and_then(|f| f()) {
            Some(held) => goal_part(&held)?,
            None => unmounted_goal(),
        };
        #[cfg(not(test))]
        let goal = unmounted_goal();
        let recovery = json!({
            "obligations": Value::Null,
            "state": "UNKNOWN",
            "why": "no recovery oversight is mounted",
        });
        Ok(json!({
            "actuators": actuators,
            "custody": custody,
            "goal": goal,
            "learned": learned,
            "obligations": Value::Null,
            "recovery": recovery,
        }))
    }
}

impl Duty for Digest {
    fn number(&self) -> u8 {
        14
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &VERBS
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(|_| false)
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let words = call.words();
        if call.op == WORDS_OP && words.first().is_some_and(|w| w == "actuators") {
            return Ok(actuators(&self.global, &words[1..]).to_value());
        }
        if call.op != WORDS_OP || words.first().map(String::as_str) != Some("digest") {
            return Err(Refusal::new("unsupported_operation"));
        }
        let caller = call.caller_text("name").unwrap_or("");
        Ok(self.serve(caller, &words[1..]).to_value())
    }
}


/// The existing sampler is a fleet setting. The digest reads the resident's SQLite ledger;
/// the separate file-based simulator in actuators::dispatch is not that resident.
fn actuators(global: &Path, args: &[String]) -> CliAnswer {
    const RATE: &str = "actuators.sampling.rate_pct";
    if asks_help(args) {
        return CliAnswer::out(0, vec![
            "usage: fleet actuators sample [--json]".into(),
            "Read the sampling rate. Use fleet digest for receipts and fleet toggle for feature switches.".into(),
        ]);
    }
    let words: Vec<_> = args.iter().map(String::as_str).filter(|w| *w != "--json").collect();
    match words.as_slice() {
        ["sample"] => {
            let product = fleetd_store::settings::products::Product::fleet(
                global, None, fleetd_store::settings::catalog::Catalog::shipped_fleet(),
            );
            let (doc, fault) = fleetd_store::settings::products::read_file_shared(&product.own_path);
            if fault.is_none() {
                let current = doc.as_deref().map(|d| fleetd_store::settings::timed::view(d, RATE, fleetd_store::settings::products::Product::now_secs()));
                let valid = |v: i64| (0..=100).contains(&v);
                let good = current.is_none_or(|v| !v.malformed && v.value.is_none_or(|n| fleetd_store::settings::val::as_i64(&n).is_some_and(valid)));
                if let Some((value, source)) = product.lookup(RATE, None).filter(|(v, _)| good && fleetd_store::settings::val::as_i64(v).is_some_and(valid)) {
                    let row = json!({"status":"observed", "key":RATE, "value":fleetd_store::settings::val::as_i64(&value), "source":source});
                    return CliAnswer::out(0, vec![pyjson::dumps_spaced(&PyJson::from(&row))]);
                }
            }
            CliAnswer::refuse(1, format!("fleet actuators sample: UNKNOWN; {RATE} did not read as a whole percent"))
        }
        ["sample", ..] => CliAnswer::refuse(2, format!("fleet actuators: no rate written; use fleet settings set {RATE} PERCENT --because TEXT")),
        _ => CliAnswer::refuse(2, "fleet actuators: no resident engine is bound for this operation; nothing ran. Use fleet digest for receipts, fleet actuators sample for the rate or fleet toggle for switches.".into()),
    }
}

fn open_ro(path: &Path) -> Result<Option<Connection>, String> {
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("{}: {e}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    conn.execute_batch("PRAGMA query_only=ON")
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some(conn))
}

fn cell(v: ValueRef<'_>) -> Result<Value, String> {
    match v {
        ValueRef::Null => Ok(Value::Null),
        ValueRef::Integer(n) => Ok(json!(n)),
        ValueRef::Real(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .ok_or_else(|| "non-finite float in sqlite store".to_owned()),
        ValueRef::Text(t) => String::from_utf8(t.to_vec())
            .map(Value::String)
            .map_err(|e| format!("invalid utf-8 in sqlite store: {e}")),
        ValueRef::Blob(_) => Err("unexpected blob in sqlite store".to_owned()),
    }
}

fn parse_json_text(v: Option<&Value>, what: &str) -> Result<Value, String> {
    let Some(Value::String(s)) = v else {
        return Err(format!("{what} is not a JSON string"));
    };
    serde_json::from_str(s).map_err(|e| format!("invalid JSON in {what}: {e}"))
}

/// Gen3 `ActuatorEngine.digest(agent_id, mark_read=False, newest=True)`.
fn actuator_rows(state_root: &Path, caller: &str) -> Result<Value, String> {
    let Some(conn) = open_ro(&state_root.join(ACTUATORS_DB))? else {
        return Ok(Value::Array(Vec::new()));
    };
    let mut stmt = conn
        .prepare("SELECT * FROM actuator_ledger WHERE agent_id=? AND seq>? ORDER BY seq DESC LIMIT ?")
        .map_err(|e| format!("actuators ledger: {e}"))?;
    let names: Vec<String> = stmt.column_names().iter().map(|s| (*s).to_owned()).collect();
    let mut rows = stmt
        .query(params![caller, 0i64, LEDGER_LIMIT])
        .map_err(|e| format!("actuators ledger query: {e}"))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| format!("actuators ledger row: {e}"))? {
        let mut m = Map::new();
        for (i, name) in names.iter().enumerate() {
            let val = row.get_ref(i).map_err(|e| format!("actuators column {name}: {e}"))?;
            m.insert(name.clone(), cell(val)?);
        }
        let data = parse_json_text(m.get("data"), "actuator_ledger.data")?;
        m.insert("data".into(), data);
        out.push(Value::Object(m));
    }
    Ok(Value::Array(out))
}

/// Gen3 `Custody.digest()` enriched with each item's `fleet undo custody:<id>`.
fn custody_part(reader: Option<&CustodyReader>) -> Value {
    let mut doc = match reader {
        Some(f) => f(CUSTODY_LIMIT),
        None => json!({"items": [], "state": "OK", "why": Value::Null}),
    };
    if let Some(items) = doc.get_mut("items").and_then(Value::as_array_mut) {
        for item in items.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                if let Some(id) = obj.get("id").and_then(Value::as_str).map(str::to_owned) {
                    obj.insert("undo".into(), Value::String(format!("fleet undo custody:{id}")));
                }
            }
        }
    }
    doc
}

/// Gen3 `learn_actuator.Actuators.digest()` over `<global>/.state/owner-actuators.sqlite`.
fn learned_part(global: &Path) -> Result<Value, String> {
    let Some(conn) = open_ro(&global.join(LEARNED_DB))? else {
        return Ok(Value::Array(Vec::new()));
    };
    let mut stmt = conn
        .prepare("SELECT key,revision,value FROM nouns WHERE value IS NOT NULL ORDER BY key")
        .map_err(|e| format!("learned nouns: {e}"))?;
    let mut rows = stmt.query([]).map_err(|e| format!("learned nouns query: {e}"))?;
    let mut nouns: Vec<(String, i64, String)> = Vec::new();
    while let Some(row) = rows.next().map_err(|e| format!("learned nouns row: {e}"))? {
        let key: String = row.get(0).map_err(|e| format!("learned key: {e}"))?;
        let rev: i64 = row.get(1).map_err(|e| format!("learned revision: {e}"))?;
        let val: String = row.get(2).map_err(|e| format!("learned value: {e}"))?;
        nouns.push((key, rev, val));
    }
    let mut out = Vec::new();
    for (key, revision, raw_value) in nouns {
        let parsed: Value = serde_json::from_str(&raw_value)
            .map_err(|e| format!("learned noun {key}: invalid JSON: {e}"))?;
        let Value::Object(mut row) = parsed else {
            return Err(format!("learned noun {key}: value is not a JSON object"));
        };
        if row.contains_key("noun") || row.contains_key("revision") {
            return Err(format!("learned noun {key}: body duplicates noun or revision"));
        }
        if row.get("kind").and_then(Value::as_str) == Some("guard_scaffold") {
            row.insert(
                "binding".into(),
                json!({"state": "UNKNOWN", "why": "gen5 has no Python ast guard_binding reader"}),
            );
        }
        let receipt: Option<i64> = conn
            .query_row(
                "SELECT id FROM receipts WHERE noun=? AND revision=? ORDER BY id DESC LIMIT 1",
                params![key, revision],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("learned receipts: {e}"))?;
        row.insert("noun".into(), Value::String(key));
        row.insert("revision".into(), json!(revision));
        if let Some(id) = receipt {
            row.insert("undo".into(), Value::String(format!("fleet undo learn:{id}")));
        }
        out.push(Value::Object(row));
    }
    Ok(Value::Array(out))
}

fn unmounted_goal() -> Value {
    json!({
        "changes": Value::Null,
        "held": Value::Null,
        "state": "UNKNOWN",
        "why": "no resident goal loop is mounted here",
    })
}

/// Gen3 `fleetd/actuator_verbs.py` `goal_digest` over a held goal summary.
#[cfg(test)]
fn goal_part(held: &Value) -> Result<Value, String> {
    let headline = held
        .get("headline")
        .cloned()
        .ok_or_else(|| "goal summary missing headline".to_owned())?;
    let changes = match held.get("changes") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(cs)) => cs
            .iter()
            .filter(|c| c.get("to").and_then(Value::as_str) == Some("lead"))
            .cloned()
            .collect(),
        Some(_) => return Err("goal summary changes is not an array".to_owned()),
    };
    let items = held
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| "goal summary missing items array".to_owned())?;
    let mut kept = Vec::new();
    for i in items {
        let state = i
            .get("state")
            .ok_or_else(|| "goal summary item missing state".to_owned())?;
        if state.as_str() == Some("OK") {
            continue;
        }
        let mut row = Map::new();
        for key in ["item", "title"] {
            let v = i
                .get(key)
                .cloned()
                .ok_or_else(|| format!("goal summary item missing {key}"))?;
            row.insert(key.into(), v);
        }
        row.insert("state".into(), state.clone());
        for key in ["since", "slowed"] {
            row.insert(key.into(), i.get(key).cloned().unwrap_or(Value::Null));
        }
        kept.push(Value::Object(row));
    }
    Ok(json!({
        "changes": changes,
        "headline": headline,
        "held": kept,
        "state": "OK",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fleet-digest-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn absent_stores_and_bound_goal_match_gen3_format() {
        let dir = scratch("absent");
        let summary = json!({
            "headline": "h",
            "changes": [{"to": "lead", "item": "a"}, {"to": "x"}],
            "items": [
                {"item": "a", "title": "A", "state": "OK"},
                {"item": "b", "title": "B", "state": "FAIL", "since": 5.0}
            ]
        });
        let duty = Digest::new(&dir, &dir).with_goal(Arc::new(move || Some(summary.clone())));
        let ans = duty.serve("seat-a", &words("--json"));
        assert_eq!(ans.rc, 0);
        assert!(ans.notes.is_empty());
        assert_eq!(
            ans.lines,
            vec![
                r#"{"actuators": [], "custody": {"items": [], "state": "OK", "why": null}, "goal": {"changes": [{"item": "a", "to": "lead"}], "headline": "h", "held": [{"item": "b", "since": 5.0, "slowed": null, "state": "FAIL", "title": "B"}], "state": "OK"}, "learned": [], "obligations": null, "recovery": {"obligations": null, "state": "UNKNOWN", "why": "no recovery oversight is mounted"}}"#
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn argv_law_and_custody_undo_enrichment() {
        let dir = scratch("argv");
        let duty = Digest::new(&dir, &dir).with_custody(Arc::new(|_limit| {
            json!({
                "state": "OK",
                "why": null,
                "items": [{"id": "rcpt-42", "state": "committed"}]
            })
        }));

        let help = duty.serve("a", &words("--help"));
        assert_eq!(help, CliAnswer::out(0, vec![USAGE.to_owned()]));

        let bad = duty.serve("a", &words("extra"));
        assert_eq!(bad, CliAnswer::refuse(2, USAGE.to_owned()));

        let ok = duty.serve("a", &[]);
        assert_eq!(ok.rc, 0);
        let doc: Value = serde_json::from_str(&ok.lines[0]).unwrap();
        assert_eq!(doc["custody"]["items"][0]["undo"], json!("fleet undo custody:rcpt-42"));
        assert_eq!(doc["goal"]["state"], json!("UNKNOWN"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guard_scaffold_reports_unknown_binding_and_symlink_refuses() {
        let dir = scratch("guard");
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        {
            let conn = Connection::open(dir.join(".state/owner-actuators.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE nouns (key TEXT PRIMARY KEY, revision INTEGER NOT NULL, value TEXT);
                 CREATE TABLE receipts (id INTEGER PRIMARY KEY, noun TEXT NOT NULL, revision INTEGER NOT NULL, before TEXT, after TEXT, undone INTEGER DEFAULT 0);
                 INSERT INTO nouns VALUES ('guard:x', 1, '{\"kind\":\"guard_scaffold\",\"scaffold\":{\"check_id\":\"tests.a.B.c\"}}');
                 INSERT INTO receipts VALUES (9, 'guard:x', 1, NULL, '{}', 0);",
            )
            .unwrap();
        }
        let duty = Digest::new(&dir, &dir);
        let ans = duty.serve("alpha", &[]);
        assert_eq!(ans.rc, 0, "{ans:?}");
        let doc: Value = serde_json::from_str(&ans.lines[0]).unwrap();
        assert_eq!(doc["learned"][0]["undo"], json!("fleet undo learn:9"));
        assert_eq!(doc["learned"][0]["binding"]["state"], json!("UNKNOWN"));

        let outside = dir.join("outside.sqlite");
        std::fs::write(&outside, b"").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(ACTUATORS_DB)).unwrap();
        let sym = duty.serve("alpha", &[]);
        assert_eq!(sym.rc, 1, "symlinked actuators.sqlite must refuse");
        assert!(sym.notes[0].contains("fleet digest: a store did not read:"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
