
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PLAIN_RULES: &str = include_str!("../../../../culture/plain/rules.md");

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

pub type Fault = (&'static str, String);

fn db_fault(e: rusqlite::Error) -> Fault {
    ("sqlite3.Error", e.to_string())
}

fn dumps(v: &Value) -> String {
    fleetd_infra::pyjson::dumps_value(v, None, true)
}

fn setting<'a>(settings: &'a BTreeMap<String, Value>, key: &str) -> Result<&'a Value, Fault> {
    settings.get(key).ok_or_else(|| ("KeyError", key.to_owned()))
}

fn number(settings: &BTreeMap<String, Value>, key: &str) -> Result<f64, Fault> {
    setting(settings, key)?.as_f64().ok_or_else(|| ("TypeError", format!("{key} is not a number")))
}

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
    Ok(if receipts.is_empty() { unchanged } else { Value::Array(receipts) })
}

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

pub const LEARN_USAGE: &str = "usage: fleet seat learn slice|undo RECEIPT";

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
fn num_or_default(settings: &BTreeMap<String, Value>, key: &str) -> Result<f64, Fault> {
    match setting(settings, key) {
        Ok(v) => v
            .as_f64()
            .ok_or_else(|| ("TypeError", format!("{key} is not a number"))),
        Err(_) => Ok(fleetd_infra::settings_read::fleet_default_f64(key)),
    }
}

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
    let window_s = num_or_default(settings, "actuators.friction.window_s")?;
    let threshold = num_or_default(settings, "actuators.friction.threshold")?;
    // NaN-safe without a negated comparison: `x <= 0.0` is false for NaN, so is_nan() has to carry it.
    if window_s.is_nan() || window_s <= 0.0 || threshold.is_nan() || threshold <= 0.0 {
        return Err((
            "ValueError",
            format!("actuators.friction.window_s and .threshold must be positive, got {window_s} and {threshold}"),
        ));
    }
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
/// Ordering: the cursor is committed AFTER the effects, never before. Committing first would lose events
/// on a crash between the two; committing last can only re-read records, and re-reading is harmless
/// because `friction_refusal` dedupes on the id through the durable `seen` table. That idempotence is
/// what makes the two-step safe, so the replay needs no shared transaction.
///
/// A saved place whose identity no longer exists is FOLLOWED, never answered UNKNOWN in silence: a retained
/// generation holding that identity is read from the saved offset, and one that is gone (pruned past
/// `friction.retain_days`) or already drained falls back to the file that exists today. Every answer NAMES
/// the file it read (`path`), so a stale saved place cannot leave the count standing still unseen. A torn
/// line stops the sweep without advancing past it.
pub fn friction_catch_up(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    at: f64,
) -> Result<Value, Fault> {
    let log = global_dir.join(".state").join("friction.jsonl");
    let meta_key = format!("cursor:{}", log.display());
    const CHUNK: u64 = 262_144;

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

    let (_boundary_file, identity, size) = open_log(&log)?;
    let mut read = log.clone();
    let mut applied = 0i64;
    let mut rotated = Value::Null;

    let mut sources: Vec<(PathBuf, u64)> = Vec::new();
    match &stored {
        Some((old_ident, old_off)) if old_ident != &identity || size < *old_off => {
            let off = (*old_off).max(0) as u64;
            match retained_generation(&log, old_ident, at, settings) {
                Some(gen) if len_of(&gen) as u64 >= off => {
                    sources.push((gen.clone(), off));
                    read = gen;
                    rotated["reason"] = json!("source rotated: the saved place is a retained generation");
                }
                Some(gen) => {
                    sources.push((gen.clone(), 0));
                    read = log.clone();
                    rotated["reason"] = json!("source rotated: the saved place is past the generation it named");
                }
                None => {
                    read = log.clone();
                    rotated["reason"] = json!(
                        "source rotated: the saved place names a file that no longer exists, read the one that does"
                    );
                }
            }
            rotated["saved_identity"] = old_ident.clone();
            rotated["read"] = json!(read.display().to_string());
            sources.push((log.clone(), 0));
        }
        // The saved place is this file: continue from it, and commit its own offset.
        Some((_, old_off)) => sources.push((log.clone(), (*old_off).max(0) as u64)),
        None => sources.push((log.clone(), 0)),
    }

    let mut stop = 0u64;
    for (path, from) in sources {
        let (file, _, len) = open_log(&path)?;
        // Bounded, not the whole file: a refusal costs the new bytes and not the log.
        let (to, n) = sweep(global_dir, settings, file, from.min(len.max(0) as u64), CHUNK)?;
        applied += n;
        if path == log {
            // The committed cursor is the boundary file's own: it is the file the next wake opens.
            stop = to;
        }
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

    let mut answer = json!({
        "status": "caught_up",
        "applied": applied,
        "offset": stop,
        // The file this sweep read, named every time: a reader that names what it read cannot stand still
        // on a saved place nobody can see.
        "path": read.display().to_string(),
    });
    if !rotated.is_null() {
        answer["rotated"] = rotated;
    }
    Ok(answer)
}

/// Drain `file` from `from`, applying every whole refusal row to the digest, and return the byte offset it
/// stopped at. A torn line stops the sweep without advancing past it, so the next sweep reads it whole.
fn sweep(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    mut file: std::fs::File,
    from: u64,
    chunk: u64,
) -> Result<(u64, i64), Fault> {
    use std::io::{Read, Seek, SeekFrom};

    file.seek(SeekFrom::Start(from))
        .map_err(|e| ("IOError", format!("seek: {e}")))?;
    let mut buf = Vec::new();
    file.by_ref()
        .take(chunk)
        .read_to_end(&mut buf)
        .map_err(|e| ("IOError", format!("read: {e}")))?;

    let mut applied = 0i64;
    let mut stop = from;
    let mut cursor = 0usize;
    while cursor < buf.len() {
        let nl = match buf[cursor..].iter().position(|b| *b == b'\n') {
            Some(p) => p,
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
        let ts = doc.get("ts").and_then(Value::as_str).unwrap_or("");
        let at = match fleetd_infra::time::parse_ts_epoch(ts) {
            Some(v) => v,
            None => break,
        };
        if id.is_empty() || guard.is_empty() {
            break;
        }
        friction_refusal(global_dir, guard, id, settings, at)?;
        applied += 1;
        stop = from + cursor as u64;
    }
    Ok((stop, applied))
}

/// The ledger file at `path`, opened without following a link, with its `[dev, ino]` and length.
fn open_log(path: &Path) -> Result<(std::fs::File, Value, i64), Fault> {
    use std::os::unix::fs::MetadataExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let file = fleetd_infra::fs::open_no_follow(path, &mut opts, false).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ("NoLog", "no friction log yet".into()),
        _ => ("IOError", format!("open {}: {e}", path.display())),
    })?;
    let md = file.metadata().map_err(|e| ("IOError", format!("stat {}: {e}", path.display())))?;
    let identity = json!([md.dev(), md.ino()]);
    let size = md.len() as i64;
    Ok((file, identity, size))
}

/// The bytes at `path`, or 0 when it does not read.
fn len_of(path: &Path) -> i64 {
    std::fs::symlink_metadata(path).map(|m| m.len() as i64).unwrap_or(0)
}

/// The retained generation of `base` that IS the file the saved place names: `[dev, ino]` is stable across a
/// rename, so a generation whose identity matches the saved one is the same file it read, under its new name.
/// `fleetd_infra::friction::generations` is the mechanism that already walks the rotation (the `fleet friction`
/// census and the mood row read through it); its list ends with the boundary file itself, which this caller
/// opens on its own, so the match is taken over the generations before it.
fn retained_generation(base: &Path, saved: &Value, at: f64, settings: &BTreeMap<String, Value>) -> Option<PathBuf> {
    let retain = num_or_default(settings, "friction.retain_days")
        .unwrap_or_else(|_| fleetd_infra::settings_read::fleet_default_f64("friction.retain_days")) as i64;
    let (want_dev, want_ino) = identity_of(saved)?;
    use std::os::unix::fs::MetadataExt;
    fleetd_infra::friction::generations(base, None, at, retain)
        .into_iter()
        .take_while(|path| path != base)
        .find(|path| {
            fleetd_infra::fs::pin_no_follow(path).ok().is_some_and(|file| {
                file.metadata().is_ok_and(|m| {
                    m.is_file()
                        && m.dev() == want_dev
                        && m.ino() == want_ino
                })
            })
        })
}

/// The `[dev, ino]` identity a saved place holds, as `(dev, ino)`. None for one that is not that shape.
fn identity_of(saved: &Value) -> Option<(u64, u64)> {
    let pair = saved.as_array()?;
    let (dev, ino) = (pair.first()?.as_u64()?, pair.get(1)?.as_u64()?);
    Some((dev, ino))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_view_without_store_is_unknown_and_creates_nothing() {
        let dir = std::env::temp_dir().join(format!("slice-view-{}", std::process::id()));
        let got = slice_view(&dir, PLAIN_RULES, 20);
        assert_eq!(got, json!({"state": "UNKNOWN", "why": "no owner-actuator store yet", "lines": null, "turns": null}));
        assert!(!dir.exists());
    }
}
