//! The owner-rulings slice's firing record, read only: gen3 fleetd/learn_actuator.py:285 `slice_view` over
//! `<global>/.state/owner-actuators.sqlite`, with `Actuators.slice_record` (:121) and fleetd/owner_rulings.py:8 `lines`.
//! The console's Slice page and `fleet seat learn slice` read it; the read never creates the store and never writes it.
//!
//! [`slice_turn`] is the store's producer, gen3's `slice_turn` (learn_actuator.py:310) and `Actuators._apply`'s
//! `slice.turn` arm (:226), fired by the hooks duty at each Stop that ends a turn (gen3 fleetd/hooks/settle.py:81), and
//! [`undo`] (`fleet seat learn undo N`, [`seat_learn`]) reverts one of its receipts; both open the store through
//! `open_store`, the only path that creates it, in gen3's schema, so a gen3-written and a gen5-written store read alike. The slice's lines are the plain culture's `culture/plain/rules.md`, carried byte-identical
//! from gen3 (PROVENANCE.json) and shipped in this binary as gen3 ships it in its tree.

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

/// gen3 fleetd/owner_rulings.py:5 `RULES`: the plain culture's slice, as the release carries it.
pub const PLAIN_RULES: &str = include_str!("../../../../culture/plain/rules.md");

/// gen3 owner_rulings.py:8 `lines`: `{id: text}` in file order, from `^- \[([a-z_]+)\] (.*?)(?=\n- \[|\Z)` (multiline,
/// dot-all), each text's white space folded to one space. A later duplicate id keeps the first one's place.
pub fn lines(rules: &str) -> Vec<(String, String)> {
    let starts: Vec<usize> = rules
        .match_indices("- [")
        .map(|(i, _)| i)
        .filter(|&i| i == 0 || rules.as_bytes()[i - 1] == b'\n')
        .collect();
    let mut out: Vec<(String, String)> = Vec::new();
    for (n, &at) in starts.iter().enumerate() {
        let rest = &rules[at + 3..];
        let key_len = rest.bytes().take_while(|b| b.is_ascii_lowercase() || *b == b'_').count();
        if key_len == 0 || !rest[key_len..].starts_with("] ") {
            continue;
        }
        let body_at = at + 3 + key_len + 2;
        // The lazy text stops before the `\n` of the next `- [` line, else at the end.
        let end = starts.get(n + 1).map_or(rules.len(), |&next| next - 1).max(body_at);
        let text = rules[body_at..end].split_whitespace().collect::<Vec<_>>().join(" ");
        let key = rest[..key_len].to_owned();
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = text,
            None => out.push((key, text)),
        }
    }
    out
}

fn unknown(why: String) -> Value {
    json!({"state": "UNKNOWN", "why": why, "lines": null, "turns": null})
}

/// gen3 learn_actuator.py:285 `slice_view(home, newest)`: UNKNOWN when no store exists yet, when it does not open, or when
/// its record does not read; otherwise `slice_record(newest)`.
pub fn slice_view(global_dir: &Path, rules: &str, newest: usize) -> Value {
    let path = global_dir.join(".state").join("owner-actuators.sqlite");
    let file = match fleetd_infra::fs::open_no_follow(
        &path,
        std::fs::OpenOptions::new().read(true),
        true,
    ) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return unknown("no owner-actuator store yet".into());
        }
        Err(e) => return unknown(format!("store unread: {e}")),
    };
    match file.metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return unknown("store unread: not a regular file".into()),
        Err(e) => return unknown(format!("store unread: {e}")),
    }
    // Read only: gen3 opens through `Actuators`, whose schema step creates nothing a gen3-made store lacks.
    let db = match Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) {
        Ok(db) => db,
        Err(e) => return unknown(format!("store unread: {e}")),
    };
    if let Err(e) = db.busy_timeout(Duration::from_secs(1)) {
        return unknown(format!("store unread: {e}"));
    }
    slice_record(&db, rules, newest).unwrap_or_else(|e| unknown(format!("slice record unread: {e}")))
}

/// A stored JSON text, or the error that names why it is not one.
fn parse(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| format!("a stored value is no JSON: {e}"))
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// gen3 learn_actuator.py:121 `Actuators.slice_record(newest)`: which slice line fired on which observed turn, and per line
/// whether it fired on the right turns (fired and not overridden). A line that fired on no observed turn has no share: it
/// is UNKNOWN, never 0 and never 100; with no observed turn at all the record is UNKNOWN with the unmeasured count.
fn slice_record(db: &Connection, rules: &str, newest: usize) -> Result<Value, String> {
    let sql = |e: rusqlite::Error| e.to_string();
    let mut turns: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
    {
        let mut st = db.prepare("SELECT id,used,overridden FROM slice_turns ORDER BY seq DESC").map_err(sql)?;
        let mut rows = st.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let (id, used, over): (String, String, String) =
                (row.get(0).map_err(sql)?, row.get(1).map_err(sql)?, row.get(2).map_err(sql)?);
            turns.push((id, strings(&parse(&used)?), strings(&parse(&over)?)));
        }
    }
    let unmeasured: i64 = db.query_row("SELECT count(*) FROM slice_unmeasured", [], |r| r.get(0)).map_err(sql)?;
    let streaks = match db.query_row("SELECT value FROM meta WHERE key=?", ["slice"], |r| r.get::<_, String>(0)) {
        Ok(text) => parse(&text)?,
        Err(rusqlite::Error::QueryReturnedNoRows) => json!({}),
        Err(e) => return Err(e.to_string()),
    };
    let mut out_lines = Vec::new();
    for (key, text) in lines(rules) {
        let fired: Vec<&str> =
            turns.iter().filter(|(_, u, o)| u.contains(&key) || o.contains(&key)).map(|(id, _, _)| id.as_str()).collect();
        let wrong = turns.iter().filter(|(_, _, o)| o.contains(&key)).count();
        let share = (!fired.is_empty())
            .then(|| (((fired.len() - wrong) as f64 / fired.len() as f64) * 1000.0).round() / 1000.0);
        let streak = |field: &str| streaks.get(&key).and_then(|s| s.get(field)).cloned().unwrap_or(Value::Null);
        out_lines.push(json!({
            "line": key, "text": text, "observed": turns.len(), "fired": fired.len(), "overridden": wrong,
            "right_share": share, "state": if fired.is_empty() { "UNKNOWN" } else { "observed" },
            "fired_on": fired.iter().take(newest).collect::<Vec<_>>(),
            "unused_streak": streak("unused"), "overridden_streak": streak("overridden"),
        }));
    }
    let mut candidates = Vec::new();
    {
        let mut st = db
            .prepare("SELECT value FROM nouns WHERE key LIKE 'candidate:%' AND value IS NOT NULL ORDER BY key")
            .map_err(sql)?;
        let mut rows = st.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let noun = parse(&row.get::<_, String>(0).map_err(sql)?)?;
            let text = noun.get("text").cloned().ok_or("a candidate noun has no text")?;
            candidates.push(json!({"text": text, "state": "UNKNOWN", "why": "calibration covers the public slice ids only"}));
        }
    }
    let observed = !turns.is_empty();
    let shown: Vec<Value> =
        turns.iter().take(newest).map(|(id, u, o)| json!({"id": id, "used": u, "overridden": o})).collect();
    Ok(json!({
        "state": if observed { "observed" } else { "UNKNOWN" },
        "why": if observed { Value::Null } else { Value::String(format!("no observed slice.turn recorded yet ({unmeasured} unmeasured)")) },
        "observed_turns": turns.len(), "unmeasured_turns": unmeasured, "lines": out_lines, "turns": shown,
        "candidates": candidates,
    }))
}

/// gen3 `Actuators.__init__` (learn_actuator.py:62-81): the store's tables, created when missing.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS seen (id TEXT PRIMARY KEY);
    CREATE TABLE IF NOT EXISTS nouns (key TEXT PRIMARY KEY, revision INTEGER NOT NULL, value TEXT);
    CREATE TABLE IF NOT EXISTS receipts (id INTEGER PRIMARY KEY, noun TEXT NOT NULL,
        revision INTEGER NOT NULL, before TEXT, after TEXT, undone INTEGER DEFAULT 0);
    CREATE TABLE IF NOT EXISTS slice_turns (seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL,
        used TEXT NOT NULL, overridden TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS slice_unmeasured (seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL);
";

/// A writer fault, as gen3's `hookrecord.swallow` files it: the exception's class name and its message. A store fault is
/// filed as the base class `sqlite3.Error`, where gen3 names the subclass Python raised (usually `OperationalError`).
pub type Fault = (&'static str, String);

fn db_fault(e: rusqlite::Error) -> Fault {
    ("sqlite3.Error", e.to_string())
}

/// gen3 `_json`: `json.dumps(value, sort_keys=True)`. gen3 also passes ensure_ascii=False; this spells non-ASCII as
/// `\uXXXX`, which every reader parses to the same value (slice ids themselves are ASCII).
fn dumps(v: &Value) -> String {
    fleetd_infra::pyjson::dumps_value(v, None, true)
}

fn setting<'a>(settings: &'a BTreeMap<String, Value>, key: &str) -> Result<&'a Value, Fault> {
    settings.get(key).ok_or_else(|| ("KeyError", key.to_owned()))
}

fn number(settings: &BTreeMap<String, Value>, key: &str) -> Result<f64, Fault> {
    setting(settings, key)?.as_f64().ok_or_else(|| ("TypeError", format!("{key} is not a number")))
}

/// gen3 alive_toggles.py:202 `enabled(setting, "actuators")`: on only when `actuators.enabled` == True (Python's `==`).
fn actuators_on(settings: &BTreeMap<String, Value>) -> Result<bool, Fault> {
    let v = setting(settings, "actuators.enabled")?;
    Ok(v == &Value::Bool(true) || v.as_f64() == Some(1.0))
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// `[a-z][a-z0-9-]{1,40}(?![\w-])` at the start of `s`: the name's byte length. The run is maximal, since a shorter one
/// would leave a `[a-z0-9-]` char for the lookahead to refuse.
fn name_at(s: &str) -> Option<usize> {
    if !s.starts_with(|c: char| c.is_ascii_lowercase()) {
        return None;
    }
    let len = s.bytes().take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-').count();
    ((2..=41).contains(&len) && !s[len..].starts_with(is_word)).then_some(len)
}

/// gen3 `SLICE_REF.finditer` (learn_actuator.py:307, `(?<![\w-])(?:rule:)?([a-z][a-z0-9-]{1,40})(?![\w-])`) when
/// `overridden` is false; the `rule:<id>:overridden` markers (`(?<![\w-])rule:([a-z][a-z0-9-]{1,40}):overridden(?![\w-])`,
/// :343) when true. Each yields its group, non-overlapping, left to right.
fn slice_refs(text: &str, overridden: bool) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut prev: Option<char> = None;
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let mut hit = None;
        if !prev.is_some_and(is_word) {
            let prefixed = rest.strip_prefix("rule:").and_then(|r| name_at(r).map(|n| (5, n)));
            hit = if overridden {
                prefixed.filter(|&(at, n)| {
                    rest[at + n..].strip_prefix(":overridden").is_some_and(|t| !t.starts_with(is_word))
                }).map(|(at, n)| (at, n, at + n + ":overridden".len()))
            } else {
                prefixed.or_else(|| name_at(rest).map(|n| (0, n))).map(|(at, n)| (at, n, at + n))
            };
        }
        match hit {
            Some((at, n, end)) => {
                out.insert(rest[at..at + n].to_owned());
                prev = rest[..end].chars().next_back();
                i += end;
            }
            None => {
                let c = rest.chars().next().unwrap_or_default();
                prev = Some(c);
                i += c.len_utf8();
            }
        }
    }
    out
}

/// Python's `x or y` over a payload value, then `"%s" % x`: a missing or falsy value gives way to the next.
fn truthy_text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Null | Value::Bool(false) => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) if n.as_f64() == Some(0.0) => None,
        Value::Array(a) if a.is_empty() => None,
        Value::Object(o) if o.is_empty() => None,
        other => Some(other.to_string()),
    }
}

/// gen3 learn_actuator.py:310 `slice_turn`, the slice-calibration producer: one typed `slice.turn` per Stop that ends a
/// turn, from the turn's final answer. A turn that names a slice line (`rule:prevention`, or the bare id) USED it; one that
/// marks it `rule:<id>:overridden` overrode it; a turn that names none is UNMEASURED, never "unused". None when the answer
/// is empty; `{"status": "disabled"}` under the global actuator off, before any store is touched. The caller files a fault
/// and lets the Stop go on (gen3's `except Exception: hookrecord.swallow("owner_actuator.slice", exc)`).
pub fn slice_turn(
    global_dir: &Path,
    rules: &str,
    payload: &Map<String, Value>,
    settings: &BTreeMap<String, Value>,
    now: f64,
) -> Result<Option<Value>, Fault> {
    let Some(answer) = payload.get("last_assistant_message").and_then(Value::as_str).filter(|a| !a.trim().is_empty())
    else {
        return Ok(None);
    };
    if !actuators_on(settings)? {
        return Ok(Some(json!({"status": "disabled"})));
    }
    let known = lines(rules);
    let is_known = |k: &String| known.iter().any(|(key, _)| key == k);
    let named: BTreeSet<String> = slice_refs(answer, false).into_iter().filter(is_known).collect();
    let overridden: BTreeSet<String> = slice_refs(answer, true).into_iter().filter(is_known).collect();
    let session = truthy_text(payload.get("session_id")).unwrap_or_else(|| "?".into());
    let turn = truthy_text(payload.get("prompt_id"))
        .or_else(|| truthy_text(payload.get("turn")))
        .unwrap_or_else(|| format!("{}", now.trunc() as i64));
    let id = format!("slice:{session}:{turn}");
    let observed = !named.is_empty() || !overridden.is_empty();
    let used: Vec<String> = named.difference(&overridden).cloned().collect();
    let over: Vec<String> = overridden.into_iter().collect();
    let mut db = open_store(global_dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_fault)?;
    let out = apply_turn(&tx, &known, settings, &id, observed, &used, &over)?;
    tx.commit().map_err(db_fault)?;
    Ok(Some(out))
}

/// gen3 `Actuators(path)`: the parent made, the file created 0600 when missing (never through a link), the schema.
fn open_store(global_dir: &Path) -> Result<Connection, Fault> {
    let dir = global_dir.join(".state");
    let os = |e: std::io::Error| ("OSError", e.to_string());
    std::fs::DirBuilder::new().recursive(true).mode(0o777).create(&dir).map_err(os)?;
    let path = dir.join("owner-actuators.sqlite");
    // O_CREAT|O_EXCL|O_NOFOLLOW reports EEXIST (AlreadyExists) on an existing symlink rather than ELOOP,
    // so re-open without O_CREAT|O_EXCL to verify a regular file before sqlite opens the path.
    let _pinned = match fleetd_infra::fs::open_no_follow(
        &path,
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600),
        true,
    ) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let file = fleetd_infra::fs::open_no_follow(
                &path,
                std::fs::OpenOptions::new().read(true),
                true,
            )
            .map_err(os)?;
            if !file.metadata().map_err(os)?.is_file() {
                return Err(("OSError", "owner-actuators.sqlite is not a regular file".into()));
            }
            file
        }
        Err(e) => return Err(os(e)),
    };
    let db = Connection::open(&path).map_err(db_fault)?;
    db.busy_timeout(Duration::from_secs(1)).map_err(db_fault)?;
    db.execute_batch(SCHEMA).map_err(db_fault)?;
    Ok(db)
}

/// gen3 `_apply`'s `slice.turn` arm (learn_actuator.py:226-241), inside `apply`'s one transaction, with its `seen` dedupe.
fn apply_turn(
    db: &Connection,
    known: &[(String, String)],
    settings: &BTreeMap<String, Value>,
    id: &str,
    observed: bool,
    used: &[String],
    overridden: &[String],
) -> Result<Value, Fault> {
    let unchanged = json!({"status": "unchanged"});
    if db.query_row("SELECT 1 FROM seen WHERE id=?", [id], |_| Ok(())).optional().map_err(db_fault)?.is_some() {
        return Ok(json!({"status": "unchanged", "reason": "duplicate event"}));
    }
    let keep = number(settings, "actuators.slice_calibration.record_turns")?.trunc() as i64;
    if !observed {
        // Counted for the firing record's denominator, never as a turn the slice did not fire on.
        db.execute("INSERT OR IGNORE INTO slice_unmeasured(id) VALUES (?)", [id]).map_err(db_fault)?;
        db.execute("DELETE FROM slice_unmeasured WHERE seq <= (SELECT max(seq) FROM slice_unmeasured) - ?", [keep])
            .map_err(db_fault)?;
        return Ok(json!({"status": "UNKNOWN", "reason": "slice use unmeasured"}));
    }
    let threshold = number(settings, "actuators.slice_calibration.threshold")?;
    let prior = match db.query_row("SELECT value FROM meta WHERE key=?", ["slice"], |r| r.get::<_, String>(0)).optional() {
        Ok(Some(text)) => serde_json::from_str(&text).map_err(|e| ("JSONDecodeError", e.to_string()))?,
        Ok(None) => json!({}),
        Err(e) => return Err(db_fault(e)),
    };
    let (state, proposals) = calibrate(&prior, known, id, used, overridden, threshold)?;
    db.execute("INSERT OR REPLACE INTO meta VALUES (?,?)", params!["slice", dumps(&state)]).map_err(db_fault)?;
    db.execute(
        "INSERT OR IGNORE INTO slice_turns(id,used,overridden) VALUES (?,?,?)",
        params![id, dumps(&json!(used)), dumps(&json!(overridden))],
    )
    .map_err(db_fault)?;
    db.execute("DELETE FROM slice_turns WHERE seq <= (SELECT max(seq) FROM slice_turns) - ?", [keep]).map_err(db_fault)?;
    let mut receipts = Vec::new();
    for p in &proposals {
        let key = format!("slice:{}:{}", p["line"].as_str().unwrap_or(""), p["reason"].as_str().unwrap_or(""));
        receipts.push(put(db, &key, p)?);
    }
    db.execute("INSERT INTO seen VALUES (?)", [id]).map_err(db_fault)?;
    // gen3 `result or dict(status="unchanged")`: an empty list of receipts is falsy.
    Ok(if receipts.is_empty() { unchanged } else { Value::Array(receipts) })
}

/// gen3 owner_rulings.py:14 `slice_calibration`: fold one measured turn into the per-line streaks; a streak reaching the
/// threshold is a proposal to the lead's digest, never an edit of the slice. Threshold counts consecutive turns.
fn calibrate(
    prior: &Value,
    known: &[(String, String)],
    turn: &str,
    used: &[String],
    overridden: &[String],
    threshold: f64,
) -> Result<(Value, Vec<Value>), Fault> {
    if threshold < 1.0 {
        return Err(("ValueError", "threshold must be positive".into()));
    }
    let prior = prior.as_object().ok_or_else(|| ("AttributeError", "the slice streaks are not an object".to_owned()))?;
    let count = |old: &Value, field: &str| old.get(field).and_then(Value::as_i64).unwrap_or(0);
    let (mut state, mut proposals) = (Map::new(), Vec::new());
    for (key, _) in known {
        let old = prior.get(key).cloned().unwrap_or_else(|| json!({}));
        if old.get("turn").and_then(Value::as_str) == Some(turn) {
            state.insert(key.clone(), old);
            continue;
        }
        let unused = if used.contains(key) { 0 } else { count(&old, "unused") + 1 };
        let over = if overridden.contains(key) { count(&old, "overridden") + 1 } else { 0 };
        for (reason, n) in [("unused", unused), ("overridden", over)] {
            if n as f64 == threshold {
                proposals.push(json!({"kind": "slice_calibration", "line": key, "reason": reason, "turns": n,
                    "status": "proposed", "destination": "lead_digest"}));
            }
        }
        state.insert(key.clone(), json!({"turn": turn, "unused": unused, "overridden": over}));
    }
    Ok((Value::Object(state), proposals))
}

/// gen3 `Actuators._put`: a noun's next revision and its reversible receipt, or null when the value is unchanged.
fn put(db: &Connection, key: &str, value: &Value) -> Result<Value, Fault> {
    let row: Option<(i64, Option<String>)> = db
        .query_row("SELECT revision,value FROM nouns WHERE key=?", [key], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(db_fault)?;
    let (revision, before) = row.unwrap_or((0, None));
    let after = dumps(value);
    if before.as_deref() == Some(after.as_str()) {
        return Ok(Value::Null);
    }
    db.execute("INSERT OR REPLACE INTO nouns VALUES (?,?,?)", params![key, revision + 1, after]).map_err(db_fault)?;
    db.execute(
        "INSERT INTO receipts(noun,revision,before,after) VALUES (?,?,?,?)",
        params![key, revision + 1, before, after],
    )
    .map_err(db_fault)?;
    let receipt = db.last_insert_rowid();
    Ok(json!({"id": receipt, "noun": key, "revision": revision + 1, "status": "observed",
        "evidence": "local durable write; content remains attested", "undo": format!("fleet seat learn undo {receipt}")}))
}

/// gen3 learn_actuator.py:146 `Actuators.undo(receipt)`: restore the receipt's noun to its before value at revision+1 and
/// mark the receipt undone, inside one immediate transaction; "unchanged" when it was undone already, "refused" when newer
/// work touched the noun since, "UNKNOWN" when no such receipt exists. The answer to every `undo` recipe [`put`] hands
/// out ("fleet seat learn undo N"). Rescued from lane/gen5-learn-undo-1205 (deac8583a8 learn.rs `undo`).
pub fn undo(global_dir: &Path, receipt: i64) -> Result<Value, Fault> {
    let mut db = open_store(global_dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_fault)?;
    type Row = (String, i64, Option<String>, Option<String>, i64);
    let row: Option<Row> = tx
        .query_row("SELECT noun,revision,before,after,undone FROM receipts WHERE id=?", [receipt], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, Option<i64>>(4)?.unwrap_or(0)))
        })
        .optional()
        .map_err(db_fault)?;
    let Some((noun, revision, before, after, undone)) = row else {
        return Ok(json!({"status": "UNKNOWN", "reason": "receipt not found"}));
    };
    if undone != 0 {
        return Ok(json!({"status": "unchanged", "reason": "already undone"}));
    }
    let current: Option<(i64, Option<String>)> = tx
        .query_row("SELECT revision,value FROM nouns WHERE key=?", [&noun], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(db_fault)?;
    if current != Some((revision, after)) {
        return Ok(json!({"status": "refused", "reason": "newer work touched this noun"}));
    }
    tx.execute("UPDATE nouns SET revision=?,value=? WHERE key=?", params![revision + 1, before, noun]).map_err(db_fault)?;
    tx.execute("UPDATE receipts SET undone=1 WHERE id=?", [receipt]).map_err(db_fault)?;
    tx.commit().map_err(db_fault)?;
    Ok(json!({"status": "observed", "noun": noun, "revision": revision + 1, "action": "undone"}))
}

/// `fleet seat learn`'s usage as gen5 serves it: the two words this record names (the console's "Same facts: fleet seat
/// learn slice" and every receipt's "fleet seat learn undo N"). gen3's `apply`, `digest` and `tail` are not served here.
pub const LEARN_USAGE: &str = "usage: fleet seat learn slice|undo RECEIPT";

/// gen3 seats/verbs.py:432 `learn(ctx, args)`, its `slice` and `undo N` arms: `slice` reads (never creates) the store;
/// `undo N` needs `settings.set` (`caps`, the caller's attested capabilities) and runs [`undo`]. Each answer is gen3's
/// `json_answer` (indent 2, sorted keys), rc 0; a fault or a bad receipt number is gen3's `refused(str(exc))`, rc 2.
pub fn seat_learn(global_dir: &Path, caps: Option<&BTreeSet<String>>, args: &[String]) -> fleetd_infra::duty::CliAnswer {
    use fleetd_infra::duty::CliAnswer;
    let json_answer = |v: &Value| {
        CliAnswer::out(0, fleetd_infra::pyjson::dumps_value(v, Some(2), true).split('\n').map(str::to_owned).collect())
    };
    match args {
        [w] if w == "slice" => json_answer(&slice_view(global_dir, PLAIN_RULES, 20)),
        [w, n] if w == "undo" => {
            if !fleetd_seats::identity::has_capability(caps, "settings.set") {
                return CliAnswer::refuse(2, "fleet seat learn: missing settings.set capability".to_owned());
            }
            let Ok(receipt) = n.trim().parse::<i64>() else {
                return CliAnswer::refuse(2, format!("invalid literal for int() with base 10: '{n}'"));
            };
            match undo(global_dir, receipt) {
                Ok(v) => json_answer(&v),
                Err((_, why)) => CliAnswer::refuse(2, why),
            }
        }
        _ => CliAnswer::refuse(2, LEARN_USAGE.to_owned()),
    }
}

/// An absent key takes its catalog default (`shipped_fleet.json`: `actuators.friction.window_s` 3600,
/// `.threshold` 3); a key that is present but not a number REFUSES rather than being silently defaulted.
fn num_or_default(settings: &BTreeMap<String, Value>, key: &str, default: f64) -> Result<f64, Fault> {
    match setting(settings, key) {
        Ok(v) => v
            .as_f64()
            .ok_or_else(|| ("TypeError", format!("{key} is not a number"))),
        Err(_) => Ok(default),
    }
}

/// gen3 `Actuators._apply`'s `hook.refused` arm (learn_actuator.py:215-225), one proposal per check per bucket.
///
/// DIVERGENCE FROM GEN3, stated because it is real and narrow: gen3 counts refusals per check per bucket and
/// its `_put` (learn_actuator.py:97-107) issues a NEW receipt whenever the noun's value changes — which is every
/// time the count changes, i.e. on each new refusal past the first. This arm proposes once for a check in a
/// bucket and issues nothing for the refusals after it, so no further receipt is written for that bucket.
/// The proposal COUNT is not a divergence: gen3's own test
/// (tests/fleetd/test_owner_rulings_and_toggles.py:78-88) asserts `len(digest()) == 1` for three refusals.
///
/// gen3's window semantics are kept exactly: `window = int(at // window_s)` is a BUCKET INDEX, not a slide.
/// Dedupe is durable in the existing `meta` table, so a restart proposes nothing twice. An absent setting key
/// takes the catalog default; a value that is not a number refuses.
/// `event_id` is the refusal's own stable identity, the counterpart of gen3's `seen` table
/// (learn_actuator.py:72-81, fed at :215-225): a refusal delivered twice — the same guard run retried, or a
/// hook that fires again for one event — must not be counted twice. Durable, so a restart does not re-count it.
pub fn friction_refusal(
    global_dir: &Path,
    check: &str,
    event_id: &str,
    settings: &BTreeMap<String, Value>,
    at: f64,
) -> Result<Option<Value>, Fault> {
    if !actuators_on(settings)? {
        return Ok(Some(json!({"status": "disabled"})));
    }
    let window_s = num_or_default(settings, "actuators.friction.window_s", 3600.0)?;
    let threshold = num_or_default(settings, "actuators.friction.threshold", 3.0)?;
    // NaN-safe without a negated comparison: `x <= 0.0` is false for NaN, so is_nan() has to carry it.
    if window_s.is_nan() || window_s <= 0.0 || threshold.is_nan() || threshold <= 0.0 {
        return Err((
            "ValueError",
            format!("actuators.friction.window_s and .threshold must be positive, got {window_s} and {threshold}"),
        ));
    }
    // gen3 learn_actuator.py:215 `int(at // window_s)`: a bucket index, not a sliding window.
    if event_id.is_empty() {
        return Err(("ValueError", "friction_refusal needs a stable, non-empty event id".into()));
    }
    let bucket = (at / window_s).floor() as i64;
    let count_key = format!("friction:{check}:{bucket}");
    let proposed_key = format!("friction:{check}:{bucket}:proposed");
    let seen_key = format!("friction:seen:{event_id}");

    let mut db = open_store(global_dir)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_fault)?;

    // gen3's `seen`, and gen5 already has the table for it (SCHEMA `seen (id TEXT PRIMARY KEY)`, the same
    // one `slice_turn` dedupes through at slice.rs:338,368). One event counts once, ever, across restarts.
    let seen = tx
        .query_row("SELECT 1 FROM seen WHERE id=?", [&seen_key], |_| Ok(()))
        .optional()
        .map_err(db_fault)?
        .is_some();
    if seen {
        // Report the bucket's current count so a caller can see the digest state without re-applying.
        let count: i64 = tx
            .query_row("SELECT value FROM meta WHERE key=?", [&count_key], |r| r.get::<_, String>(0))
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        tx.commit().map_err(db_fault)?;
        return Ok(Some(json!({"status": "duplicate", "event_id": event_id, "count": count})));
    }
    tx.execute("INSERT INTO seen VALUES (?)", [&seen_key])
        .map_err(db_fault)?;

    let counted: i64 = tx
        .query_row("SELECT value FROM meta WHERE key=?", [&count_key], |r| r.get::<_, String>(0))
        .optional()
        .map_err(db_fault)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        + 1;
    tx.execute("INSERT OR REPLACE INTO meta VALUES (?,?)", params![count_key, counted.to_string()])
        .map_err(db_fault)?;

    if (counted as f64) < threshold {
        tx.commit().map_err(db_fault)?;
        return Ok(Some(json!({"status": "counted", "count": counted, "window": bucket})));
    }

    // The one divergence from gen3, and it is about RECEIPTS only. gen3's `_put`
    // (learn_actuator.py:97-107) writes a receipt whenever the noun's value moves, and the count moves on
    // every refusal, so gen3 issues a new receipt each time. Here the bucket proposes once; refusals after
    // it still grow the digest entry's count — gen3's own oracle asserts that count reaches 3
    // (tests/fleetd/test_owner_rulings_and_toggles.py:78-88) — but issue no further receipt. An earlier
    // version of this function stopped the count at the threshold; that was my dedupe marker leaking into
    // the observable, not a requirement, and it failed the oracle.
    let already = tx
        .query_row("SELECT 1 FROM meta WHERE key=?", [&proposed_key], |_| Ok(()))
        .optional()
        .map_err(db_fault)?
        .is_some();
    if already {
        tx.commit().map_err(db_fault)?;
        return Ok(Some(json!({
            "kind": "friction",
            "check_id": check,
            "window": bucket,
            "count": counted,
            "status": "counted",
            "proposal": Value::Null,
            "note": "bucket already proposed; the count grows, no new receipt",
        })));
    }
    tx.execute(
        "INSERT OR REPLACE INTO meta VALUES (?,?)",
        params![proposed_key, counted.to_string()],
    )
    .map_err(db_fault)?;
    tx.commit().map_err(db_fault)?;

    Ok(Some(json!({
        "kind": "friction",
        "check_id": check,
        "window": bucket,
        "count": counted,
        "status": "proposed",
        "destination": "lead_digest",
    })))
}

/// Consume `.state/friction.jsonl` from this store's cursor and apply every refusal not yet applied.
///
/// This is the delivery path, and it exists because a callback cannot be the only one. gen3's
/// `Actuators.tail` (learn_actuator.py:244-280) consumes the appended log from a cursor held in `meta`
/// with a source identity of [dev, ino]; codex f9385bfb named the window it closes — a restart between
/// the producer's append and this arm's apply must still catch up. The duty slot is a wake hint that
/// calls this. The log is the boundary, and the record's own `id` is the event id (settle/friction.rs
/// writes it), never a second id invented here.
///
/// Ordering: the cursor is committed AFTER the effects, never before. Committing first would lose events
/// on a crash between the two; committing last can only re-read records, and re-reading is harmless
/// because `friction_refusal` dedupes on the id through the durable `seen` table. That idempotence is
/// what makes the two-step safe, so the replay needs no shared transaction.
///
/// A source that changed identity or shrank returns UNKNOWN rather than silently replaying a whole log
/// (gen3's words at learn_actuator.py:249-250), and a torn line stops the sweep without advancing past it.
pub fn friction_catch_up(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    _at: f64,
) -> Result<Value, Fault> {
    use std::io::{Read, Seek, SeekFrom};

    let log = global_dir.join(".state").join("friction.jsonl");
    let meta_key = format!("cursor:{}", log.display());
    // Bounded, not the whole file: gen3's tail reads a chunk from the cursor (learn_actuator.py:246
    // `limit=262144`), and codex 0325920f held the version that read the entire growing log per refusal.
    const CHUNK: u64 = 262_144;

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut file = fleetd_infra::fs::open_no_follow(&log, &mut opts, false)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ("NoLog", "no friction log yet".into()),
            _ => ("IOError", format!("open {}: {e}", log.display())),
        })?;
    let md = file.metadata().map_err(|e| ("IOError", format!("stat {}: {e}", log.display())))?;
    use std::os::unix::fs::MetadataExt;
    let identity = json!([md.dev(), md.ino()]);
    let size = md.len() as i64;

    let stored: Option<(Value, i64)> = {
        let db = open_store(global_dir)?;
        let row = db
            .query_row("SELECT value FROM meta WHERE key=?", [&meta_key], |r| r.get::<_, String>(0))
            .optional()
            .map_err(db_fault)?;
        row.map(|v| {
            let j: Value = serde_json::from_str(&v).unwrap_or(Value::Null);
            let off = j.get("offset").and_then(Value::as_i64).unwrap_or(0);
            let id = j.get("identity").cloned().unwrap_or(Value::Null);
            (id, off)
        })
    };

    // A different file, or one that shrank: rotated or truncated. gen3 refuses to replay that silently
    // (learn_actuator.py:249-250), and so does this.
    if let Some((old_ident, old_off)) = &stored {
        if old_ident != &identity || size < *old_off {
            return Ok(json!({"status": "UNKNOWN", "reason": "source rotated or truncated"}));
        }
    }

    let from = stored.map(|s| s.1.max(0) as u64).unwrap_or(0).min(size.max(0) as u64);
    // Seek to the cursor and read a bounded chunk, so a refusal costs the new bytes and not the log.
    file.seek(SeekFrom::Start(from))
        .map_err(|e| ("IOError", format!("seek {}: {e}", log.display())))?;
    let mut buf = Vec::new();
    file.by_ref()
        .take(CHUNK)
        .read_to_end(&mut buf)
        .map_err(|e| ("IOError", format!("read {}: {e}", log.display())))?;

    let mut applied = 0i64;
    let mut stop = from;
    let mut cursor = 0usize;
    while cursor < buf.len() {
        let nl = match buf[cursor..].iter().position(|b| *b == b'\n') {
            Some(p) => p,
            // No newline: either the writer has not finished, or the chunk cut mid-line. Either way stop
            // without advancing past it, so the next wake reads it whole.
            None => break,
        };
        let end = cursor + nl;
        let line = &buf[cursor..end];
        cursor = end + 1;
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            stop = from + cursor as u64;
            continue;
        }
        let doc: Value = match serde_json::from_slice(line) {
            Ok(v) => v,
            Err(_) => break,
        };
        let id = doc.get("id").and_then(Value::as_str).unwrap_or("");
        let guard = doc.get("guard").and_then(Value::as_str).unwrap_or("");
        // Bucket by the row's OWN timestamp, as gen3 did (`friction._epoch(event["ts"])`,
        // learn_actuator.py:274). Bucketing a replayed row by wake time would let a restart move an
        // event into a different window, which codex 0325920f held.
        let ts = doc.get("ts").and_then(Value::as_str).unwrap_or("");
        let at = match fleetd_infra::time::parse_ts_epoch(ts) {
            Some(v) => v,
            // Unplaceable in a window: stop rather than drop a refusal on the floor.
            None => break,
        };
        if id.is_empty() || guard.is_empty() {
            break;
        }
        friction_refusal(global_dir, guard, id, settings, at)?;
        applied += 1;
        stop = from + cursor as u64;
    }

    {
        let mut db = open_store(global_dir)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_fault)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta VALUES (?,?)",
            params![meta_key, json!({"identity": identity, "offset": stop}).to_string()],
        )
        .map_err(db_fault)?;
        tx.commit().map_err(db_fault)?;
    }

    Ok(json!({
        "status": "caught_up",
        "applied": applied,
        "offset": stop,
        "read": buf.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_port_owner_rulings_regex() {
        let keys: Vec<String> = lines(PLAIN_RULES).into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["authority", "prevention", "evidence", "routing", "scope", "oversight", "calibration"]);
        let got = lines("# t\n- [a] one\n  two\n\n- [b_c] x\n- [Bad] no\n- [a] again\n  end\n");
        // Any `- [` line ends the text before it, a valid key or not (`[Bad]` ends b_c and is dropped, as Python's
        // re.findall gives); a duplicate keeps its first place.
        assert_eq!(got, [("a".to_owned(), "again end".to_owned()), ("b_c".to_owned(), "x".to_owned())]);
    }

    #[test]
    fn slice_view_without_store_is_unknown_and_creates_nothing() {
        let dir = std::env::temp_dir().join(format!("slice-view-{}", std::process::id()));
        let got = slice_view(&dir, PLAIN_RULES, 20);
        assert_eq!(got, json!({"state": "UNKNOWN", "why": "no owner-actuator store yet", "lines": null, "turns": null}));
        assert!(!dir.exists());
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("slice-turn-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn settings(enabled: Value, keep: i64, threshold: i64) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("actuators.enabled".to_owned(), enabled),
            ("actuators.slice_calibration.record_turns".to_owned(), json!(keep)),
            ("actuators.slice_calibration.threshold".to_owned(), json!(threshold)),
        ])
    }

    fn stop(prompt: &str, answer: &str) -> Map<String, Value> {
        json!({"session_id": "s", "prompt_id": prompt, "last_assistant_message": answer}).as_object().unwrap().clone()
    }

    /// gen3 SLICE_REF and the overridden marker, as Python's re.finditer reads them (expected sets taken from gen3's regex).
    #[test]
    fn slice_refs_port_gen3_regexes() {
        let refs = |t: &str| slice_refs(t, false).into_iter().collect::<Vec<_>>();
        let over = |t: &str| slice_refs(t, true).into_iter().collect::<Vec<_>>();
        assert_eq!(refs("Held rule:prevention; rule:evidence:overridden."), ["evidence", "overridden", "prevention"]);
        assert_eq!(over("Held rule:prevention; rule:evidence:overridden."), ["evidence"]);
        // A word char or `-` before, or after, refuses the name (Unicode words too); so do uppercase and one letter.
        assert_eq!(refs("xrule:scope pre-scope scope_x Scope a rule:Scope"), ["pre-scope", "rule", "scope", "xrule"]);
        assert!(refs("é-scope éscope -scope _scope").is_empty());
        assert_eq!(refs(&format!("{} ok", "a".repeat(42))), ["ok"]);
        assert_eq!(refs("routing,scope.authority"), ["authority", "routing", "scope"]);
        let decoys = "rule:scope:overriddenx rule:scope:overridden_ xrule:scope:overridden";
        assert_eq!(refs(decoys), ["overridden", "overriddenx", "scope", "xrule"]);
        assert!(over(decoys).is_empty());
    }

    /// gen3 slice_turn -> _apply's slice.turn arm: the observed and unmeasured turns, the dedupe, the store's schema and
    /// JSON spelling, the streaks, a proposal at the threshold, the trim, and the global off creating nothing. Every
    /// expected value is what gen3 20365020 `Actuators.apply` wrote for these turns.
    #[test]
    fn slice_turn_ports_gen3_producer_and_apply_arm() {
        let dir = scratch("parity");
        let off = slice_turn(&dir, PLAIN_RULES, &stop("p0", "rule:scope"), &settings(json!(false), 2, 2), 0.0);
        assert_eq!(off, Ok(Some(json!({"status": "disabled"}))));
        assert_eq!(slice_turn(&dir, PLAIN_RULES, &stop("p0", "  "), &settings(json!(true), 2, 2), 0.0), Ok(None));
        assert!(!dir.exists(), "neither an off switch nor an empty answer creates the store");

        let on = settings(json!(true), 2, 2);
        let first = slice_turn(&dir, PLAIN_RULES, &stop("p1", "rule:scope and authority; rule:routing:overridden"), &on, 0.0);
        assert_eq!(first, Ok(Some(json!({"status": "unchanged"}))));
        let dup = slice_turn(&dir, PLAIN_RULES, &stop("p1", "rule:scope"), &on, 0.0);
        assert_eq!(dup, Ok(Some(json!({"status": "unchanged", "reason": "duplicate event"}))));
        let none = slice_turn(&dir, PLAIN_RULES, &json!({"last_assistant_message": "Done."}).as_object().unwrap().clone(), &on, 7.9);
        assert_eq!(none, Ok(Some(json!({"status": "UNKNOWN", "reason": "slice use unmeasured"}))));
        // The second observed turn: routing's override streak and every unnamed line's unused streak reach 2.
        let second = slice_turn(&dir, PLAIN_RULES, &stop("p2", "rule:scope rule:routing:overridden"), &on, 0.0).unwrap().unwrap();
        let nouns: Vec<&str> = second.as_array().unwrap().iter().filter_map(|r| r["noun"].as_str()).collect();
        assert_eq!(nouns, ["slice:prevention:unused", "slice:evidence:unused", "slice:routing:unused", "slice:routing:overridden",
            "slice:oversight:unused", "slice:calibration:unused"]);
        assert_eq!(second[0]["undo"], "fleet seat learn undo 1");
        slice_turn(&dir, PLAIN_RULES, &stop("p3", "rule:calibration"), &on, 0.0).unwrap();

        let path = dir.join(".state/owner-actuators.sqlite");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let db = Connection::open(&path).unwrap();
        let turns: Vec<(String, String, String)> = db.prepare("SELECT id,used,overridden FROM slice_turns ORDER BY seq").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
        assert_eq!(turns, [("slice:s:p2".into(), "[\"scope\"]".into(), "[\"routing\"]".into()),
            ("slice:s:p3".into(), "[\"calibration\"]".into(), "[]".into())], "record_turns keeps the newest 2");
        let unmeasured: String = db.query_row("SELECT id FROM slice_unmeasured", [], |r| r.get(0)).unwrap();
        assert_eq!(unmeasured, "slice:?:7", "no session or prompt id: `?` and the second");
        let streaks: String = db.query_row("SELECT value FROM meta WHERE key='slice'", [], |r| r.get(0)).unwrap();
        assert!(streaks.starts_with("{\"authority\": {\"overridden\": 0, \"turn\": \"slice:s:p3\", \"unused\": 2}, "), "{streaks}");
        let noun: String = db.query_row("SELECT value FROM nouns WHERE key='slice:routing:overridden'", [], |r| r.get(0)).unwrap();
        assert_eq!(noun, "{\"destination\": \"lead_digest\", \"kind\": \"slice_calibration\", \"line\": \"routing\", \
            \"reason\": \"overridden\", \"status\": \"proposed\", \"turns\": 2}");
        let seen: i64 = db.query_row("SELECT count(*) FROM seen", [], |r| r.get(0)).unwrap();
        assert_eq!(seen, 3, "observed turns are seen; the unmeasured one is only counted");
        let view = slice_view(&dir, PLAIN_RULES, 20);
        assert_eq!((&view["observed_turns"], &view["unmeasured_turns"]), (&json!(2), &json!(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

}
