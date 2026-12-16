//! The witness's kept heads for a log, read through fabd: gen3 `fleetd/notaryread.py` `witness_rows`, `_store_behind`
//! and `_witness_scope`, and `fabd/client.py` `witness_every` (fleetd-rebuild 7e2b6155). A status reads the witness's
//! FIRST and LATEST kept heads, paged from where the last status stopped; an audit reads every one, nothing held.
//!
//! The transport is fabd's client, duty 3's (ledger row py_file:fabd/client.py): gen5 has no fab client that binds a
//! client root yet, so [`bind`] answers why for a root that names one, and the status says the witness could not be
//! read, as gen3 says it for a root that does not bind (gap row blackbox/01-front-router/gap-notary-witness-through-fab-client.json).

use fleetd_infra::pyjson::PyJson;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What a witness call can end in, as gen3's client raises it.
#[derive(Debug)]
pub enum CallError {
    /// No reply in the bound: `Unreachable` whose text says `timed out`.
    TimedOut(String),
    /// Any other unreachable channel.
    Unreachable(String),
    /// fabd's refusal, its text.
    Refused(String),
    /// A reply that cannot be shown whole (`witness_every`'s ValueError).
    Invalid(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::TimedOut(s) | CallError::Unreachable(s) | CallError::Refused(s) | CallError::Invalid(s) => f.write_str(s),
        }
    }
}

/// A bound fab client: where it calls, the project and repo it asks by, and one call.
pub trait Fabd: Send + Sync {
    /// The gateway or socket the binding goes to, as text (part of what is held's key).
    fn place(&self) -> String;
    fn project(&self) -> String;
    fn repo(&self) -> String;
    fn call(&self, request: &Map<String, Value>, timeout: Duration) -> Result<Value, CallError>;
}

/// Bind a client root to its fabd. gen5's fab client is duty 3's and not built: a root that names one is not read.
pub fn bind(root: &Path) -> Result<Box<dyn Fabd>, String> {
    Err(format!(
        "{} names a fab client, which is not supported in fleet 0.1 yet",
        root.join("fabd-client.json").display()
    ))
}

/// What the check was handed: the first and latest kept heads, or every one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
    Endpoints,
    Every,
}

impl Read {
    pub fn word(self) -> &'static str {
        match self {
            Read::Endpoints => "endpoints",
            Read::Every => "every",
        }
    }
}

/// The rows, the witness's key (hex), its id, and what the rows are; or why none were read.
pub struct Rows {
    pub rows: Vec<Value>,
    pub pk: Option<String>,
    pub id: String,
    pub read: Read,
}

#[derive(Clone, Default)]
struct Held {
    through: i64,
    first: Option<Value>,
    last: Option<Value>,
    pk: Option<Value>,
    id: Option<Value>,
    scope: Option<Value>,
    count: Option<i64>,
}

/// What one witness read is keyed by: the client root, the fabd it binds, the project and repo it resolved, and the log.
type Scope = (String, String, String, String, String);

/// What this process holds of each witness it read, by scope (the client root, where it binds, the project and repo,
/// the log): a refill asks only for the heads past what it read.
#[derive(Default)]
pub struct Witnesses {
    held: Mutex<HashMap<Scope, Held>>,
}

fn count(v: Option<&Value>) -> Option<i64> {
    v.filter(|v| !v.is_boolean()).and_then(Value::as_i64)
}

fn reply_rows(v: &Value) -> Vec<Value> {
    v.get("rows").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn with_after(base: &Map<String, Value>, after: Option<i64>) -> Map<String, Value> {
    let mut ask = base.clone();
    if let Some(a) = after { ask.insert("after".into(), a.into()); }
    ask
}

/// `_store_behind`: the reply's own `latest` and `count` say the store no longer holds what was read.
fn store_behind(reply: &Value, through: i64, count_was: Option<i64>) -> bool {
    let behind_latest = reply.get("latest").is_some_and(|l| through >= 0 && (l.is_null() || count(Some(l)).is_some_and(|n| n < through)));
    behind_latest || matches!((count(reply.get("count")), count_was), (Some(kept), Some(was)) if kept < was)
}

impl Witnesses {
    /// gen3 `witness_rows`. `root` "" or a folder with no `fabd-client.json` reads no witness.
    pub fn rows(&self, root: &str, log_id: &str, every: bool, pages: usize, budget: Duration) -> Result<Rows, String> {
        let root_path = Path::new(root);
        if root.is_empty() || !root_path.join("fabd-client.json").is_file() {
            return Err("no witness is read (notary.witness_client_root names no fab client root here)".into());
        }
        let fabd = bind(root_path).map_err(|e| format!("the witness could not be read: {e}"))?;
        self.read(&*fabd, root, log_id, every, pages, budget)
    }

    pub fn read(&self, fabd: &dyn Fabd, root: &str, log_id: &str, every: bool, pages: usize, budget: Duration) -> Result<Rows, String> {
        let unread = |e: CallError| format!("the witness could not be read: {e}");
        let base = match json!({"op": "witness.heads", "project": fabd.project(), "repo": fabd.repo(), "log": log_id}) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        if every {
            let reply = witness_every(fabd, &base, budget).map_err(unread)?;
            return Ok(rows_of(&reply, reply_rows(&reply), Read::Every));
        }
        let key = (root.to_string(), fabd.place(), fabd.project(), fabd.repo(), log_id.to_string());
        let mut h = self.held.lock().ok().and_then(|m| m.get(&key).cloned()).unwrap_or(Held { through: -1, ..Held::default() });
        let (started, mut cut_short, mut held_any) = (Instant::now(), true, h.first.is_some() || h.scope.is_some());
        for _ in 0..pages {
            let left = budget.saturating_sub(started.elapsed());
            if left.is_zero() { break; }
            let reply = match fabd.call(&with_after(&base, Some(h.through)), left) {
                Ok(r) => r,
                Err(CallError::TimedOut(_)) if h.through >= 0 => break,
                Err(CallError::Refused(why)) if why.contains("unknown witness.heads field") => {
                    let left = budget.saturating_sub(started.elapsed());
                    if left.is_zero() { break; }
                    let whole = match fabd.call(&base, left) {
                        Ok(r) => r,
                        Err(CallError::TimedOut(_)) if h.through >= 0 => break,
                        Err(e) => return Err(unread(e)),
                    };
                    return Ok(rows_of(&whole, reply_rows(&whole), Read::Every));
                }
                Err(e) => return Err(unread(e)),
            };
            let named = reply.get("scope").filter(|s| s.is_object()).cloned();
            let other_key = h.pk.is_some() && reply.get("witness_pk") != h.pk.as_ref();
            if other_key || ((held_any || h.first.is_some()) && named != h.scope) || store_behind(&reply, h.through, h.count) {
                // Another witness key, other project and repo ids, or a store wiped or replaced under the same key: what
                // was held is not this store's, and the store is read from its first.
                self.forget(&key);
                h = Held { through: -1, ..Held::default() };
                held_any = false;
                continue;
            }
            (h.pk, h.id, h.scope) = (reply.get("witness_pk").cloned(), reply.get("witness").cloned(), named);
            if let Some(c) = count(reply.get("count")) { h.count = Some(c); }
            let rows: Vec<Value> = reply_rows(&reply).into_iter().filter(|r| count(r.get("seq")).is_some()).collect();
            if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
                h.first.get_or_insert_with(|| first.clone());
                h.last = Some(last.clone());
                h.through = count(last.get("seq")).unwrap_or(h.through);
            }
            if h.scope.is_some() {
                held_any = true;
                if let Ok(mut m) = self.held.lock() { m.insert(key.clone(), h.clone()); }
            }
            if reply.get("more").is_none_or(|m| m != &Value::Bool(true)) || rows.is_empty() {
                cut_short = false;
                break;
            }
        }
        if cut_short {
            return Err(format!(
                "the witness is still being read: its kept heads are read through entry {} so far, {pages} pages a status; {}",
                h.through,
                if h.scope.is_some() {
                    "the next status goes on from there".to_string()
                } else {
                    format!("this fabd does not name the project and repo it resolved, so nothing is held between statuses and a store past {pages} pages is never read whole here (a fabd with witness scope ids is)")
                }
            ));
        }
        let mut rows: Vec<Value> = [h.first, h.last].into_iter().flatten().collect();
        if rows.len() == 2 && rows[0] == rows[1] { rows.truncate(1); }
        Ok(rows_of(&json!({"witness_pk": h.pk, "witness": h.id}), rows, Read::Endpoints))
    }

    fn forget(&self, key: &Scope) {
        if let Ok(mut m) = self.held.lock() { m.remove(key); }
    }
}

fn rows_of(reply: &Value, rows: Vec<Value>, read: Read) -> Rows {
    let id = match reply.get("witness") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "None".into(),
        Some(other) => other.to_string(),
    };
    Rows { rows, pk: reply.get("witness_pk").and_then(Value::as_str).map(str::to_owned), id, read }
}

/// fabd/client.py `witness_every`: every row a witness keeps for the log as one reply, or an error when any page did not
/// arrive or the rows cannot be shown whole.
pub fn witness_every(fabd: &dyn Fabd, base: &Map<String, Value>, budget: Duration) -> Result<Value, CallError> {
    let (mut rows, mut tail) = (Vec::<Value>::new(), Vec::<Value>::new());
    let (mut first, mut after, mut through_was) = (None::<Value>, None::<i64>, None::<i64>);
    for page_no in 1..=100_000u64 {
        let reply = fabd.call(&with_after(base, after), budget)?;
        match &first {
            None => first = Some(reply.clone()),
            Some(f) if reply.get("witness_pk") != f.get("witness_pk") || reply.get("scope") != f.get("scope") => {
                return Err(CallError::Invalid("the witness's key or scope changed between pages".into()));
            }
            _ => {}
        }
        let fresh: Vec<Value> = reply_rows(&reply).into_iter().filter(|r| !tail.contains(r)).collect();
        rows.extend(fresh.iter().cloned());
        if !fleetd_infra::json::truthy_opt(reply.get("more")) {
            let mut whole = first.unwrap_or_default();
            if let Value::Object(m) = &mut whole {
                m.remove("through");
                if let Some(seq) = rows.last().and_then(|r| r.get("seq")).cloned() { m.insert("through".into(), seq); }
                m.extend([("rows".into(), Value::Array(rows)), ("more".into(), false.into()), ("pages".into(), page_no.into())]);
            }
            return Ok(whole);
        }
        let Some(through) = count(reply.get("through")).filter(|t| through_was.is_none_or(|w| *t >= w)) else {
            return Err(CallError::Invalid(format!("the witness's pages do not move forward past entry {}", through_was.map_or("None".into(), |w| w.to_string()))));
        };
        if reply.get("whole_entries") == Some(&Value::Bool(true)) {
            if Some(through) == through_was {
                return Err(CallError::Invalid(format!("the witness's pages do not move forward past entry {through}")));
            }
            (tail, after) = (Vec::new(), Some(through));
        } else {
            if Some(through) == through_was && fresh.is_empty() {
                return Err(CallError::Invalid(format!("this fabd can end a page between two rows of one entry, and its page past entry {through} brought nothing new: whether it holds another row for that entry cannot be shown")));
            }
            let carried = if Some(through) == through_was { tail } else { Vec::new() };
            tail = carried.into_iter().chain(fresh).filter(|r| count(r.get("seq")) == Some(through)).collect();
            after = Some(through.checked_sub(1).ok_or_else(|| CallError::Invalid(format!("the witness's page cursor {through} is out of range")))?);
        }
        through_was = Some(through);
    }
    Err(CallError::Invalid("the witness answered more than 100000 pages".into()))
}


/// A witness row as the check reads it.
pub fn py(rows: &[Value]) -> Vec<PyJson> {
    rows.iter().map(PyJson::from).collect()
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ExtremeThrough(AtomicBool);

    impl Fabd for ExtremeThrough {
        fn place(&self) -> String { "p".into() }
        fn project(&self) -> String { "proj".into() }
        fn repo(&self) -> String { "repo".into() }
        fn call(&self, _request: &Map<String, Value>, _timeout: Duration) -> Result<Value, CallError> {
            if !self.0.swap(true, Ordering::SeqCst) {
                Ok(serde_json::json!({
                    "witness": "w",
                    "witness_pk": "00",
                    "more": true,
                    "through": i64::MIN,
                    "rows": [{"seq": i64::MIN}],
                }))
            } else {
                Ok(serde_json::json!({"witness": "w", "witness_pk": "00", "more": false, "rows": []}))
            }
        }
    }

    #[test]
    fn witness_every_rejects_i64_min_through_without_panic() {
        let fabd = ExtremeThrough(AtomicBool::new(false));
        let res = witness_every(&fabd, &Map::new(), Duration::from_secs(1));
        assert!(
            matches!(res, Err(CallError::Invalid(_))),
            "i64::MIN through cursor must fail closed as Invalid, not panic: {res:?}"
        );
    }
}
