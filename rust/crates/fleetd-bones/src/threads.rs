//! Loose threads: an anomaly stays open, aged and owned until a reading closes it (`fleet q threads`). Gen3
//! rust/crates/fleetd-bones/src/threads.rs (edbc1853e4, 12-02), with hotfix 408f7b6d7626 (12-04): every thread names the
//! reading that closes it ([`closes_on`], stamped on each row as `closes_on`, on the page and in the listing), and
//! `fleet q threads`, the command every loose-thread page names, answers on the front that serves the page.
//!
//! Owner, 2026-12-02: "imbue an actual constant sense of curiousity about 'flakes' 'UNKNOWN' sensors ... the classes of
//! things that just get ignored in a flood of urgent priorities". A seat's head is wiped at every fold; this record is the
//! head that is not.
//!
//! RECORDS ONLY, ONE COMPUTER. Threads are computed from records other owners already write:
//! - board (`bones.threads.board`): the board's data.json (`bones.threads.board_path`): a row reading UNKNOWN, or measured
//!   longer ago than `bones.threads.board_stale_s`, is a thread `board:<row key>`; a board whose data.json is older than
//!   `bones.threads.board_data_stale_s` is one thread, `board:data`. The row reading a fresh value closes it.
//! - flakes (`bones.threads.flakes`): a red that passed on a rerun at the same sha, from the trunk keeper's record and its
//!   flakes.jsonl FLAKED rows past a byte cursor, keyed `flake:<test id>@<sha12>`; a commit on main naming the test closes it.
//!   Where the record carries `flakes.thread_commits` (the keeper's `tasks.trunk_keeper.flake_thread_commits`, written by
//!   fleetd-gates keeper/flakes.rs), only a test red ALONE at that many distinct commits keeps that key ([`FlakeIndex`]); a
//!   red in a part that was green alone (the keeper's `flakes.contention`, keyed by the colliding modules) and a red-alone
//!   test below the bar file under one [`CONTENTION`] thread, open while the keeper's window holds a sighting of it,
//!   closed (`quiet`) when it holds none, reopened by the next; an open per-test thread the record now files elsewhere is
//!   folded into that thread each look ([`fold`]). gen3 4e405cd69925, 12-05: 238 of 261 open flake threads were one
//!   contention event filed once per test per commit, and the 3 tests red alone at 2+ commits drowned.
//! - cures (`bones.threads.cures`): a commit on main saying `cures <board row key>`; once the live release carries it and
//!   `bones.threads.cure_settle_s` has passed, a row still reading what it read before is `cure:<row key>@<sha12>`.
//! - verbs (`bones.threads.verbs`): the score board follower's ratchet state: a smoke verb that flapped
//!   `bones.threads.flap_changes` times is `verb:<verb>`; its last `bones.threads.flap_settle_runs` all ok close it.
//!
//! A source that cannot be read is itself a thread, `unread:<source>`, closed by its next read. A NOTE NEVER CLOSES A
//! THREAD: a thread closes only on a reading, recorded in `closed_by`. ONE ROW PER THREAD in one jsonl
//! (`bones.threads.path`), rewritten whole each look, cursors beside it in `<path>.state.json`. ONE MENTION: an open owned
//! thread older than `bones.threads.age_bar_s` is delivered to its owner once (key `loose-thread:<key>`), at most
//! `bones.threads.mentions_per_look` a look; UNOWNED threads are flagged in the listing, never paged.
//!
//! THE CURSOR IS A SPEED, NOT A FENCE (gen3 lane/ds41f-thread-strand-1206, 12-06, task/13534). An open
//! `flake:<test>@<sha12>` names the commit it was red at, so the commits that can cure it are bounded: its own
//! sha..tip. A look reads that range for each open per-test flake whose sha is not the tip, at most
//! bones.threads.git_first_n commits a row, and a commit in it naming the test closes the row even when the trunk
//! cursor ran past that commit before the row was written (12-05: four rows on the live record, their cure already an
//! ancestor of the cursor, read `cursor..main` as empty for ever and nothing could close them). Widening the matcher
//! was measured and refused: a bare `test_a` names 689 commits, `test_c` 112. A row whose curing commit never landed
//! stays open: the range is bounded by what landed after its own red, never by the whole trunk.
//!
//! The look runs on the bones clock as the `threads` projection ([`mount`]) every `bones.threads.look_s`, gen3's cadence:
//! its readings are time (the age bar, a board row's staleness), and the board it reads is rewritten every 20 s, so a
//! look on each rewrite would cost fifteen times gen3's; `fleet q threads [--json] [--owner SEAT]
//! [--all]` reads the record it writes. The git-fed sources (flakes, cures) read the measured checkout the trunk keeper
//! judges ([`Place`]); a front that binds none reads flakes as unread, naming why, as gen3 does.

use fleetd_infra::json::truthy_opt;
use fleetd_infra::time::pk_span;
use crate::clock::{Body, Ctx, Mount, Outcome};
use crate::tails::py_str;
use crate::Bones;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

pub const UNOWNED: &str = "UNOWNED";
pub const OPEN: &str = "open";
pub const CLOSED: &str = "closed";
pub const SOURCES: [&str; 4] = ["board", "flakes", "cures", "verbs"];
/// Sources whose observation is the current state of something (re-seen after a close reopens it), as against a
/// historical event at a sha (a flake, a cure), which stays closed when the same record is read again.
pub const LIVE: [&str; 3] = ["board", "verbs", "unread"];
/// A contention thread's key prefix (fleetd-gates keeper/flakes.rs CONTENTION): the keeper names the colliding modules,
/// never a test or a commit, so one contention event is one thread however many tests and commits it reddened.
pub const CONTENTION: &str = "contention:";

/// Whether a thread is current state that reopens when seen after a close: a live source's, or a contention thread
/// (open while the keeper's window holds a sighting of it).
fn is_live(source: &str, key: &str) -> bool {
    LIVE.contains(&source) || key.starts_with(CONTENTION)
}
/// The keyed delivery's prefix: `loose-thread:<thread key>`.
pub const MENTION_PREFIX: &str = "loose-thread:";

/// gen3's shipped catalog defaults for the organ's settings, read where the state root's flat settings name none.
pub const DEFAULTS: [(&str, &str); 22] = [
    ("bones.threads.look_s", "300"),
    ("bones.threads.path", "\"{global}/.state/loose-threads.jsonl\""),
    ("bones.threads.board", "true"),
    ("bones.threads.flakes", "true"),
    ("bones.threads.cures", "true"),
    ("bones.threads.verbs", "true"),
    ("bones.threads.board_path", "\"\""),
    ("bones.threads.board_stale_s", "21600"),
    ("bones.threads.board_data_stale_s", "600"),
    ("bones.threads.ratchet_path", "\"{global}/.state/scoreboard-follow/ratchet-state.json\""),
    ("bones.threads.release_link", "\"{global}/artifacts/fleet/gen5/live\""),
    ("bones.threads.flap_changes", "3"),
    ("bones.threads.flap_settle_runs", "5"),
    ("bones.threads.cure_settle_s", "3600"),
    ("bones.threads.git_first_n", "200"),
    ("bones.threads.tail_first_bytes", "262144"),
    ("bones.threads.closed_keep_s", "604800"),
    ("bones.threads.history_horizon_s", "604800"),
    ("bones.threads.age_bar_s", "7200"),
    ("bones.threads.mention", "true"),
    ("bones.threads.mentions_per_look", "5"),
    ("bones.threads.owners", "[]"),
];

/// The record: thread key -> its row.
pub type Rows = BTreeMap<String, Map<String, Value>>;
/// One look's readings: thread key -> closed_by.
pub type Closes = BTreeMap<String, Value>;
/// A commit on main: (sha, commit time, message).
pub type Commit = (String, f64, String);

/// `setting(key)` -> its value: the flat settings', else gen3's default.
pub type SettingFn = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;
/// Where the git-fed sources read, or why none is bound.
pub type WhereFn = Arc<dyn Fn() -> Result<Place, String> + Send + Sync>;
/// `git(repo, args)` -> stdout, or why the command failed.
/// `deliver(seat, text, key)`: Ok when the row is written or its key was already used (the bones Tell).
pub type DeliverFn = crate::bnw::Tell;
pub type GitFn = Arc<dyn Fn(&Path, &[&str]) -> Result<String, String> + Send + Sync>;

/// Where the git-fed sources read: the measured checkout, its trunk ref and the keeper's record.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub repo: PathBuf,
    pub trunk_ref: String,
    pub keeper_record: PathBuf,
}

/// One sighting of a thread this look.
#[derive(Debug, Clone, PartialEq)]
pub struct Obs {
    pub key: String,
    pub source: String,
    /// The record's own time of the reading (a non-number reads as the look's time).
    pub at: Value,
    pub evidence: String,
    pub owner: Value,
    pub basis: Value,
    pub before: Option<Value>,
    /// (row list, entry) each appended once to the thread's row: the flake ids `<test>@<sha12>` a contention thread holds.
    pub adds: Vec<(String, String)>,
}

pub fn obs(key: impl Into<String>, source: &str, at: Value, evidence: impl Into<String>) -> Obs {
    Obs { key: key.into(), source: source.into(), at, evidence: evidence.into(), owner: Value::Null, basis: Value::Null, before: None, adds: Vec::new() }
}

fn s(v: impl Into<String>) -> Value {
    Value::String(v.into())
}

/// A time as the record writes it: an integral value as an int, as Python keeps the int it was handed.
fn num(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 {
        Value::from(f as i64)
    } else {
        Value::from(f)
    }
}

/// Python `isinstance(v, (int, float))` -> its value.
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// Python `==` over JSON values: 1 == 1.0 == True.
fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w))),
        _ => match (number(a), number(b)) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
    }
}

fn obj(pairs: &[(&str, Value)]) -> Value {
    Value::Object(pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
}

/// The first 12 characters of a sha (Python `sha[:12]`).
fn sha12(sha: &str) -> String {
    sha.chars().take(12).collect()
}

fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "'NoneType'",
        Value::Bool(_) => "'bool'",
        Value::Number(n) if n.is_f64() => "'float'",
        Value::Number(_) => "'int'",
        Value::String(_) => "'str'",
        Value::Array(_) => "'list'",
        Value::Object(_) => "'dict'",
    }
}

/// Python `for x in v or ()` over a JSON value: a list's items, a text's characters, a dict's keys; Err for a truthy
/// value that does not iterate.
fn py_iter(v: Option<&Value>) -> Result<Vec<Value>, String> {
    match v {
        Some(x) if !truthy_opt(Some(x)) => Ok(Vec::new()),
        None => Ok(Vec::new()),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(Value::String(t)) => Ok(t.chars().map(|c| s(c.to_string())).collect()),
        Some(Value::Object(m)) => Ok(m.keys().map(|k| s(k.clone())).collect()),
        Some(other) => Err(format!("TypeError: {} object is not iterable", py_type(other))),
    }
}

/// Python `(v or {}).get`'s dict: a falsy value reads as empty, a truthy non-dict is an AttributeError.
fn as_dict<'a>(v: Option<&'a Value>, empty: &'a Map<String, Value>) -> Result<&'a Map<String, Value>, String> {
    match v {
        Some(Value::Object(m)) => Ok(m),
        Some(x) if truthy_opt(Some(x)) => Err(format!("AttributeError: {} object has no attribute 'get'", py_type(x))),
        _ => Ok(empty),
    }
}

/// Python `a or b`.
fn or(a: Option<&Value>, b: Value) -> Value {
    match a {
        Some(v) if truthy_opt(Some(v)) => v.clone(),
        _ => b,
    }
}

fn str_of(v: Option<&Value>) -> String {
    py_str(v.unwrap_or(&Value::Null))
}

/// `json.dumps(v, sort_keys=True)`.
fn dumps(v: &Value) -> String {
    fleetd_infra::pyjson::dumps_value(v, None, true)
}

/// bones.threads.owners (`<key or source>=<seat>` words) -> {key or source: seat}.
pub fn owner_map(words: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(Value::Array(items)) = words {
        for word in items.iter().map(py_str) {
            if let Some((name, seat)) = word.split_once('=') {
                if !name.trim().is_empty() && !seat.trim().is_empty() {
                    out.insert(name.trim().to_string(), seat.trim().to_string());
                }
            }
        }
    }
    out
}

/// (owner, basis): the record's own owner, else the setting's for the key, else for the source, else UNOWNED.
pub fn owner_of(seen: &Obs, owners: &BTreeMap<String, String>) -> (Value, Value) {
    if truthy_opt(Some(&seen.owner)) {
        return (seen.owner.clone(), or(Some(&seen.basis), s("the record names it")));
    }
    for name in [&seen.key, &seen.source] {
        if let Some(seat) = owners.get(name.as_str()) {
            return (s(seat.clone()), s(format!("bones.threads.owners {name}")));
        }
    }
    (s(UNOWNED), s("no record or setting names an owner"))
}

fn is_unowned(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null)) || v.and_then(Value::as_str) == Some(UNOWNED)
}

fn state_of(row: &Map<String, Value>) -> Option<&str> {
    row.get("state").and_then(Value::as_str)
}

// -- the merge: the one place a thread opens, ages and closes ------------------------------------------------------------

/// -> the new record. `rows` is the record as it stood, `seen` this look's sightings, `closes` this look's readings.
/// Pure: no clock, no file. Notes ride along untouched.
pub fn merge(rows: &Rows, seen: &[Obs], closes: &Closes, now: f64, owners: &BTreeMap<String, String>, keep_closed_s: f64) -> Rows {
    let mut out = rows.clone();
    let mut seen_keys = BTreeSet::new();
    for sg in seen {
        seen_keys.insert(sg.key.clone());
        let at = number(&sg.at).unwrap_or(now);
        let (owner, basis) = owner_of(sg, owners);
        let Some(row) = out.get_mut(&sg.key) else {
            let mut row: Map<String, Value> = [
                ("key", s(sg.key.clone())),
                ("source", s(sg.source.clone())),
                ("first_seen", num(at)),
                ("last_seen", num(at)),
                ("owner", owner),
                ("owner_basis", basis),
                ("evidence", s(sg.evidence.clone())),
                ("state", s(OPEN)),
                ("closed_by", Value::Null),
                ("closed_at", Value::Null),
                ("mentioned_at", Value::Null),
                ("notes", Value::Array(Vec::new())),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
            if let Some(before) = sg.before.as_ref().filter(|b| !b.is_null()) {
                row.insert("before".into(), before.clone());
            }
            out.insert(sg.key.clone(), row);
            continue;
        };
        if state_of(row) == Some(CLOSED) {
            if !is_live(&sg.source, &sg.key) {
                continue; // the same historical record read again: it stays closed
            }
            let last = row.get("closed_by").cloned().unwrap_or(Value::Null);
            let reopened = row.get("reopened").and_then(number).map_or(0, |f| f as i64) + 1;
            row.insert("state".into(), s(OPEN));
            row.insert("first_seen".into(), num(at));
            row.insert("last_closed_by".into(), last);
            row.insert("closed_by".into(), Value::Null);
            row.insert("closed_at".into(), Value::Null);
            row.insert("reopened".into(), Value::from(reopened));
        }
        let last_seen = row.get("last_seen").filter(|v| truthy_opt(Some(v))).and_then(number).unwrap_or(at);
        row.insert("last_seen".into(), num(at.max(last_seen)));
        row.insert("evidence".into(), s(sg.evidence.clone()));
        if owner.as_str() != Some(UNOWNED) || is_unowned(row.get("owner")) {
            row.insert("owner".into(), owner);
            row.insert("owner_basis".into(), basis);
        }
    }
    for sg in seen {
        if let Some(row) = out.get_mut(&sg.key) {
            for (field, entry) in &sg.adds {
                add_entry(row, field, entry);
            }
        }
    }
    for (key, closed_by) in closes {
        let Some(row) = out.get_mut(key) else { continue };
        let live = row.get("source").and_then(Value::as_str).is_some_and(|src| is_live(src, key));
        if state_of(row) != Some(OPEN) || (seen_keys.contains(key) && live) {
            continue;
        }
        row.insert("state".into(), s(CLOSED));
        row.insert("closed_by".into(), closed_by.clone());
        row.insert("closed_at".into(), num(now));
    }
    out.retain(|_, v| {
        let closed_at = v.get("closed_at").filter(|x| truthy_opt(Some(x))).and_then(number).unwrap_or(now);
        !(state_of(v) == Some(CLOSED) && now - closed_at > keep_closed_s)
    });
    for row in out.values_mut() {
        let age = if state_of(row) == Some(OPEN) {
            let first = row.get("first_seen").and_then(number).unwrap_or(now);
            Value::from((now - first).max(0.0) as i64)
        } else {
            Value::Null
        };
        row.insert("age_s".into(), age);
    }
    out
}

// -- the sources: each a pure reading of a record -------------------------------------------------------------------------

/// (sightings, closes) of the board's data.json document.
pub fn board_readings(doc: &Value, now: f64, stale_s: f64, data_stale_s: f64) -> (Vec<Obs>, Closes) {
    let mut seen = Vec::new();
    let mut closes = Closes::new();
    let Some(at) = doc.get("at").filter(|v| v.is_number()).and_then(number) else {
        return (vec![obs("board:data", "board", num(now), "data.json carries no time 'at': the board is unread")], closes);
    };
    if now - at > data_stale_s {
        let why = format!(
            "data.json was written {} ago (bar {}): the generator stopped, so no row is judged",
            pk_span(now - at),
            pk_span(data_stale_s)
        );
        return (vec![obs("board:data", "board", num(at), why)], closes);
    }
    closes.insert(
        "board:data".into(),
        obj(&[("kind", s("value")), ("value", s(format!("data.json {} old", pk_span(now - at)))), ("at", num(at))]),
    );
    let rows = doc.get("rows").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    for m in rows.iter().filter_map(Value::as_object) {
        let Some(rkey) = m.get("key").filter(|k| truthy_opt(Some(k))) else { continue };
        let key = format!("board:{}", py_str(rkey));
        let label = py_str(&or(m.get("label"), rkey.clone()));
        if m.get("state").and_then(Value::as_str) != Some("measured") {
            let source = py_str(&or(m.get("source"), s("none")));
            seen.push(obs(key, "board", num(at), format!("{label} reads UNKNOWN (source: {source})")));
            continue;
        }
        let measured = m.get("at");
        if let Some(mt) = measured.and_then(number) {
            if at - mt > stale_s {
                let why = format!(
                    "{label} last measured {} ago (stale past {}): {}",
                    pk_span(at - mt),
                    pk_span(stale_s),
                    str_of(m.get("display"))
                );
                seen.push(obs(key, "board", num(at), why));
                continue;
            }
        }
        let when = or(measured, num(at));
        closes.insert(key, obj(&[("kind", s("value")), ("value", m.get("display").cloned().unwrap_or(Value::Null)), ("at", when)]));
    }
    (seen, closes)
}

/// {row key: [state, display]} of a board document, the before and after a cure is judged by.
pub fn board_values(doc: &Value) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for m in doc.get("rows").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
        if let Some(Value::String(k)) = m.get("key").filter(|k| truthy_opt(Some(k))) {
            let state = m.get("state").cloned().unwrap_or(Value::Null);
            let display = m.get("display").cloned().unwrap_or(Value::Null);
            out.insert(k.clone(), Value::Array(vec![state, display]));
        }
    }
    out
}

/// A FLAKED row's stamp, read as gen3 pk.strict_ts_epoch reads it (the one keeper, fleetd_infra::time).
fn iso(ts: Option<&Value>) -> Option<f64> {
    ts.and_then(Value::as_str).and_then(fleetd_infra::time::strict_ts_epoch)
}

fn sha_of(v: Option<&Value>) -> Result<String, String> {
    match v {
        Some(Value::String(t)) => Ok(sha12(t)),
        Some(other) => Err(format!("TypeError: {} object is not subscriptable", py_type(other))),
        None => Err("KeyError: 'sha'".into()),
    }
}

/// One sighting of a test red ALONE: a keeper host flake (red on its raw host, whole on another) or a FLAKED row.
struct Alone {
    test: String,
    sha: String,
    module: String,
    at: Value,
    evidence: String,
    owner: Value,
    basis: Value,
}

/// The red-alone sightings in the keeper's flakes.events and the FLAKED rows of flakes.jsonl, in that order.
fn alone_sightings(flakes: &Map<String, Value>, flaked: &[Value], now: f64) -> Result<Vec<Alone>, String> {
    let mut out = Vec::new();
    for e in py_iter(flakes.get("events"))? {
        let Some(m) = e.as_object() else { continue };
        if !truthy_opt(m.get("test")) || !truthy_opt(m.get("sha")) {
            continue;
        }
        let sha = sha_of(m.get("sha"))?;
        let test = str_of(m.get("test"));
        let module = m.get("module").and_then(Value::as_str).filter(|t| !t.is_empty()).map_or_else(|| module_of(&test), str::to_string);
        out.push(Alone {
            evidence: format!(
                "red on {}, passed on {} at {} (log {})",
                str_of(m.get("raw_host")),
                str_of(m.get("confirm_host")),
                sha,
                str_of(m.get("log"))
            ),
            test,
            sha,
            module,
            at: or(m.get("at"), num(now)),
            owner: m.get("owner").cloned().unwrap_or(Value::Null),
            basis: m.get("owner_basis").cloned().unwrap_or(Value::Null),
        });
    }
    for r in flaked {
        let Some(m) = r.as_object() else { continue };
        if m.get("event").and_then(Value::as_str) != Some("FLAKED") || !truthy_opt(m.get("sha")) {
            continue;
        }
        let sha = sha_of(m.get("sha"))?;
        let at = iso(m.get("ts")).filter(|t| *t != 0.0).map_or(num(now), num);
        for test in py_iter(m.get("tests"))? {
            let test = py_str(&test);
            out.push(Alone {
                evidence: format!(
                    "FLAKED at {} on {}, cause {} ({})",
                    sha,
                    str_of(m.get("node")),
                    str_of(m.get("cause")),
                    str_of(m.get("by"))
                ),
                module: module_of(&test),
                test,
                sha: sha.clone(),
                at: at.clone(),
                owner: Value::Null,
                basis: Value::Null,
            });
        }
    }
    Ok(out)
}

/// The module a unittest id sits in: its dotted segments up to the first that starts upper-case (a TestCase class); a
/// module-level id is its own module.
pub fn module_of(test: &str) -> String {
    let parts: Vec<&str> = test.split('.').collect();
    let n = parts.iter().position(|p| p.chars().next().is_some_and(char::is_uppercase)).unwrap_or(parts.len());
    parts[..n.max(1)].join(".")
}

/// Whether a per-test flake thread's evidence is a red-alone sighting's (`alone_sightings`' words), not a red in a part
/// that was green alone ("red, then green alone ...").
fn alone_words(evidence: &str) -> bool {
    evidence.starts_with("red on ") || evidence.starts_with("FLAKED at ")
}

/// (test, sha12) of a `flake:<test>@<sha12>` key.
fn flake_id(key: &str) -> Option<(String, String)> {
    let (test, sha) = key.strip_prefix("flake:")?.rsplit_once('@')?;
    Some((test.to_string(), sha.to_string()))
}

/// Appends `entry` to the row's `field` list once.
fn add_entry(row: &mut Map<String, Value>, field: &str, entry: &str) {
    let list = row.entry(field.to_string()).or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(items) = list {
        if !items.iter().any(|v| v.as_str() == Some(entry)) {
            items.push(s(entry));
        }
    }
}

/// What the keeper's record says a flake files under (land/keeper_flakes.py). None for a record that carries no
/// `flakes.thread_commits` (written before it): its flakes keep the per-test-per-commit key.
pub struct FlakeIndex {
    /// A test red alone at this many distinct commits or more is its own thread at each (the keeper's setting).
    pub thread_commits: usize,
    /// {test: the commits (sha12) it was red alone at}: this record's sightings, the per-test threads already filed from
    /// red-alone words, and the red-alone sightings contention threads hold (`alone`).
    pub alone_at: BTreeMap<String, BTreeSet<String>>,
    /// {(test, sha12): contention key} as the keeper's contention events name them.
    pub contention_of: BTreeMap<(String, String), String>,
}

pub fn flake_index(keeper: &Value, flaked: &[Value], rows: &Rows, now: f64) -> Result<Option<FlakeIndex>, String> {
    let empty = Map::new();
    let keeper = as_dict(Some(keeper), &empty)?;
    let flakes = as_dict(keeper.get("flakes"), &empty)?;
    let Some(n) = flakes.get("thread_commits").and_then(number) else { return Ok(None) };
    let mut alone_at: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for a in alone_sightings(flakes, flaked, now)? {
        alone_at.entry(a.test).or_default().insert(a.sha);
    }
    for (key, row) in rows {
        if let Some((test, sha)) = flake_id(key) {
            if alone_words(&str_of(row.get("evidence"))) {
                alone_at.entry(test).or_default().insert(sha);
            }
        } else if let (true, Some(Value::Array(items))) = (key.starts_with(CONTENTION), row.get("alone")) {
            for (test, sha) in items.iter().filter_map(Value::as_str).filter_map(|e| e.rsplit_once('@')) {
                alone_at.entry(test.to_string()).or_default().insert(sha.to_string());
            }
        }
    }
    let mut contention_of = BTreeMap::new();
    for e in py_iter(flakes.get("contention"))? {
        let Some(m) = e.as_object() else { continue };
        let Some(key) = m.get("key").and_then(Value::as_str).filter(|k| k.starts_with(CONTENTION)) else { continue };
        if !truthy_opt(m.get("sha")) {
            continue;
        }
        let sha = sha_of(m.get("sha"))?;
        for test in py_iter(m.get("tests"))? {
            contention_of.insert((py_str(&test), sha.clone()), key.to_string());
        }
    }
    Ok(Some(FlakeIndex { thread_commits: n.max(1.0) as usize, alone_at, contention_of }))
}

/// Sightings of reds that passed on a rerun at the same sha: the keeper record and the FLAKED rows of flakes.jsonl, and
/// the contention keys seen (the ones open while the keeper's window holds them). With no `index` every sighting is
/// keyed `flake:<test>@<sha12>`; with one, see [`FlakeIndex`].
pub fn flake_readings(
    keeper: &Value,
    flaked: &[Value],
    now: f64,
    index: Option<&FlakeIndex>,
) -> Result<(Vec<Obs>, BTreeSet<String>), String> {
    let empty = Map::new();
    let mut seen = Vec::new();
    let mut live = BTreeSet::new();
    let keeper = as_dict(Some(keeper), &empty)?;
    let judged = as_dict(keeper.get("judged"), &empty)?;
    let flakes = as_dict(keeper.get("flakes"), &empty)?;
    let alone = alone_sightings(flakes, flaked, now)?;
    if index.is_some() {
        for e in py_iter(flakes.get("contention"))? {
            let Some(m) = e.as_object() else { continue };
            let Some(key) = m.get("key").and_then(Value::as_str).filter(|k| k.starts_with(CONTENTION)) else { continue };
            if !truthy_opt(m.get("sha")) {
                continue;
            }
            let sha = sha_of(m.get("sha"))?;
            let tests: Vec<String> = py_iter(m.get("tests"))?.iter().map(py_str).collect();
            let beside: Vec<String> = py_iter(m.get("with"))?.iter().map(py_str).collect();
            let mut g = obs(
                key,
                "flakes",
                or(m.get("at"), num(now)),
                format!(
                    "{} red in its part on {} beside {}, green when its job ran it again alone, at {}: {} (log {})",
                    str_of(m.get("module")),
                    str_of(m.get("node")),
                    if beside.is_empty() { "no module its record names".to_string() } else { beside.join(", ") },
                    sha,
                    tests.join(", "),
                    str_of(m.get("log"))
                ),
            );
            g.owner = m.get("owner").cloned().unwrap_or(Value::Null);
            g.basis = m.get("owner_basis").cloned().unwrap_or(Value::Null);
            g.adds = tests.iter().map(|t| ("flakes".to_string(), format!("{t}@{sha}"))).collect();
            live.insert(key.to_string());
            seen.push(g);
        }
    }
    if let Some(Value::String(sha)) = judged.get("sha").filter(|v| truthy_opt(Some(v))) {
        let at = or(judged.get("published_at"), or(judged.get("at"), num(now)));
        let sha = sha12(sha);
        for test in py_iter(judged.get("flaky"))? {
            let test = py_str(&test);
            let evidence = format!("red, then green alone at {} in the keeper's judgement (log {})", sha, str_of(judged.get("log")));
            let Some(ix) = index else {
                seen.push(obs(format!("flake:{test}@{sha}"), "flakes", at.clone(), evidence));
                continue;
            };
            let id = (test.clone(), sha.clone());
            // A red alone is filed below; one a contention event holds was filed above.
            if ix.contention_of.contains_key(&id) || alone.iter().any(|a| a.test == test && a.sha == sha) {
                continue;
            }
            let key = format!("{CONTENTION}{}", module_of(&test));
            let mut g = obs(key.clone(), "flakes", at.clone(), evidence);
            g.adds.push(("flakes".into(), format!("{test}@{sha}")));
            live.insert(key);
            seen.push(g);
        }
    }
    for a in alone {
        let own = index.is_none_or(|ix| ix.alone_at.get(&a.test).map_or(0, BTreeSet::len) >= ix.thread_commits);
        let mut g = if own {
            obs(format!("flake:{}@{}", a.test, a.sha), "flakes", a.at, a.evidence)
        } else {
            let key = format!("{CONTENTION}{}", a.module);
            live.insert(key.clone());
            let mut g = obs(key, "flakes", a.at, format!("{}: {}", a.test, a.evidence));
            g.adds.push(("alone".into(), format!("{}@{}", a.test, a.sha)));
            g
        };
        g.owner = a.owner;
        g.basis = a.basis;
        seen.push(g);
    }
    Ok((seen, live))
}

/// Folds each open per-test flake thread that `ix` files elsewhere into that thread, and returns how many it folded:
/// a red in a part that was green alone into its contention thread (the keeper's key, else its module's), a red-alone
/// test below `thread_commits` into its module's. The folded row closes (`{kind: folded, into}`) and the thread it
/// joined lists it in `folded` and its flake id in `flakes` or `alone`, so a revert can reopen each by name. A thread
/// the fold makes takes the earliest first_seen and any mention already made of what it holds (no second page), and
/// closes as quiet in the same look when the keeper's window holds no sighting of it. Idempotent: a folded row is
/// closed, so the next look finds nothing to fold. 12-05: 238 of 261 open flake threads were one contention event filed
/// once per test per commit.
pub fn fold(rows: &mut Rows, ix: &FlakeIndex, now: f64) -> usize {
    let keys: Vec<String> = open_of(rows, "flakes").map(|(k, _)| k.clone()).filter(|k| k.starts_with("flake:")).collect();
    let mut folded = 0;
    for key in keys {
        let Some((test, sha)) = flake_id(&key) else { continue };
        let Some(row) = rows.get(&key).cloned() else { continue };
        let alone = alone_words(&str_of(row.get("evidence")));
        let target = if alone {
            if ix.alone_at.get(&test).map_or(0, BTreeSet::len) >= ix.thread_commits {
                continue;
            }
            format!("{CONTENTION}{}", module_of(&test))
        } else {
            ix.contention_of.get(&(test.clone(), sha.clone())).cloned().unwrap_or_else(|| format!("{CONTENTION}{}", module_of(&test)))
        };
        let into = rows.entry(target.clone()).or_insert_with(|| {
            let mut made = row.clone();
            made.retain(|k, _| ["first_seen", "last_seen", "owner", "owner_basis", "mentioned_at"].contains(&k.as_str()));
            made.insert("key".into(), s(target.clone()));
            made.insert("source".into(), s("flakes"));
            made.insert("evidence".into(), s("folded from the per-test flake threads it lists in `folded`"));
            made.insert("state".into(), s(OPEN));
            made.insert("closed_by".into(), Value::Null);
            made.insert("closed_at".into(), Value::Null);
            made.insert("notes".into(), Value::Array(Vec::new()));
            made
        });
        let first = |r: &Map<String, Value>, k: &str| r.get(k).and_then(number);
        if let (Some(a), Some(b)) = (first(into, "first_seen"), first(&row, "first_seen")) {
            into.insert("first_seen".into(), num(a.min(b)));
        }
        if let (Some(a), Some(b)) = (first(into, "last_seen"), first(&row, "last_seen")) {
            into.insert("last_seen".into(), num(a.max(b)));
        }
        if !truthy_opt(into.get("mentioned_at")) && truthy_opt(row.get("mentioned_at")) {
            into.insert("mentioned_at".into(), row["mentioned_at"].clone());
        }
        add_entry(into, "folded", &key);
        add_entry(into, if alone { "alone" } else { "flakes" }, &format!("{test}@{sha}"));
        if let Some(r) = rows.get_mut(&key) {
            r.insert("state".into(), s(CLOSED));
            r.insert(
                "closed_by".into(),
                obj(&[("kind", s("folded")), ("into", s(target)), ("how", s("one thread per contention event, not per test per commit"))]),
            );
            r.insert("closed_at".into(), num(now));
        }
        folded += 1;
    }
    folded
}

/// The names a commit message may use for a test: its full id and Class.method.
pub fn test_names(test: &str) -> BTreeSet<String> {
    let parts: Vec<&str> = test.split('.').collect();
    let mut out = BTreeSet::from([test.to_string()]);
    if parts.len() >= 3 {
        out.insert(parts[parts.len() - 2..].join("."));
    }
    out
}

/// The test file a unittest id sits in, as a path from the repo root: `tests.fleetd.test_a.Case.test_one` ->
/// `tests/fleetd/test_a.py`. The segments before the first upper-case one are the module; a module-level id is its own.
/// Read only to scope a commit search to the one file that holds the test, never to find the test itself.
pub fn test_file(test: &str) -> Option<String> {
    let parts: Vec<&str> = test.split('.').collect();
    let n = parts.iter().position(|p| p.chars().next().is_some_and(char::is_uppercase)).unwrap_or(parts.len());
    if n < 2 {
        return None;
    }
    Some(format!("{}.py", parts[..n].join("/")))
}

/// The commits in `since..tip` whose message names `test`: its full id, Class.method, or -- only when the search is
/// scoped to the test's own file ([`test_file`]) -- its bare function name. A bare `test_a` names 689 commits on the
/// whole trunk; a bare name inside the one file that holds it names only the commits that edited that file and called
/// the test, which measured 0-1 commits each over gen3's whole history. No `-n`: the range (`since..tip`, `since` the
/// row's own red sha) and the per-row cursor that keeps later looks to the new commits are what bound the walk, so a
/// cure older than the newest window is still found. Oldest first.
fn stranded_commits(git: &GitFn, repo: &Path, since: &str, tip: &str, test: &str) -> Result<Vec<Commit>, String> {
    let fmt = "--format=%H%x1f%ct%x1f%B%x1e";
    let range = format!("{since}..{tip}");
    let file = test_file(test);
    let mut names = test_names(test);
    if file.is_some() {
        if let Some(bare) = test.split('.').next_back() {
            names.insert(bare.to_string());
        }
    }
    // git log [options] [revision] [--] [path]: the range comes before `--`, its pathspec after.
    let mut args: Vec<String> = vec!["log".into(), fmt.into(), "--fixed-strings".into()];
    for name in &names {
        args.push(format!("--grep={name}"));
    }
    args.push(range);
    if let Some(file) = file {
        args.push("--".into());
        args.push(file);
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = git(repo, &refs)?;
    let mut got = Vec::new();
    for rec in out.split('\x1e') {
        let parts: Vec<&str> = rec.trim_matches('\n').split('\x1f').collect();
        if parts.len() == 3 && !parts[0].is_empty() {
            if let Ok(at) = parts[1].trim().parse::<f64>() {
                // git already filtered by --grep and the pathspec; the look trusts its answer, as it trusts the one
                // commits() reads.
                got.push((parts[0].to_string(), at, parts[2].to_string()));
            }
        }
    }
    got.reverse();
    Ok(got)
}

/// The reading that closes a thread, in words its page names (stamped on each row as `closes_on`): one table beside the
/// closers it describes ([`flake_closes`], [`cure_closes`], [`board_readings`], [`verb_readings`] and the look's read of
/// a source). Never a note.
pub fn closes_on(key: &str, source: &str) -> String {
    match source {
        "flakes" if key.starts_with(CONTENTION) => format!(
            "the keeper's flake window (tasks.trunk_keeper.flake_window_s) passing with no contention sighting of {}",
            &key[CONTENTION.len()..]
        ),
        "flakes" => {
            let test = named(key, "flake:");
            match test_names(&test).into_iter().find(|n| *n != test) {
                Some(short) => format!("a commit on main whose message names {short} (or {test})"),
                None => format!("a commit on main whose message names {test}"),
            }
        }
        "cures" => format!("board row {} reading a value other than the one it read when the cure was claimed", named(key, "cure:")),
        "board" if key == "board:data" => "the board's data.json written fresh again (its generator running)".into(),
        "board" => format!("board row {} reading a fresh measured value", key.strip_prefix("board:").unwrap_or(key)),
        "verbs" => format!(
            "the last bones.threads.flap_settle_runs smoke runs of {} all reading ok",
            key.strip_prefix("verb:").unwrap_or(key)
        ),
        "unread" => format!("the {} source reading again", key.strip_prefix("unread:").unwrap_or(key)),
        other => format!("UNKNOWN: no closer reads source {other}"),
    }
}

/// The text between a key's prefix and its last `@` (Python `key[len(prefix):].rsplit("@", 1)[0]`).
fn named(key: &str, prefix: &str) -> String {
    let rest = key.get(prefix.len()..).unwrap_or("");
    rest.rsplit_once('@').map_or(rest, |(a, _)| a).to_string()
}

fn open_of<'a>(rows: &'a Rows, source: &'a str) -> impl Iterator<Item = (&'a String, &'a Map<String, Value>)> + 'a {
    rows.iter().filter(move |(_, r)| r.get("source").and_then(Value::as_str) == Some(source) && state_of(r) == Some(OPEN))
}

/// {key: closed_by} for open flake threads a commit on main names; `commits` oldest first.
pub fn flake_closes(rows: &Rows, commits: &[Commit]) -> Closes {
    let mut closes = Closes::new();
    for (key, _) in open_of(rows, "flakes").filter(|(k, _)| k.starts_with("flake:")) {
        let names = test_names(&named(key, "flake:"));
        if let Some((sha, _, _)) = commits.iter().find(|(_, _, msg)| names.iter().any(|n| msg.contains(n.as_str()))) {
            closes.insert(key.clone(), obj(&[("kind", s("sha")), ("sha", s(sha.clone())), ("how", s("a commit on main names the test"))]));
        }
    }
    closes
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')
}

/// The end of a run of whitespace starting at `i`, or None when there is none (regex `\s+`).
fn spaces(t: &[char], i: usize) -> Option<usize> {
    let mut j = i;
    while j < t.len() && t[j].is_whitespace() {
        j += 1;
    }
    (j > i).then_some(j)
}

fn word_at(t: &[char], i: usize, word: &str) -> Option<usize> {
    let w: Vec<char> = word.chars().collect();
    if i + w.len() > t.len() || !t[i..i + w.len()].iter().zip(&w).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
        return None;
    }
    Some(i + w.len())
}

/// The cure pattern matched at `i` (case-insensitive), tried in the order gen3's regex engine tries it (optional words
/// `the`, `board`, `row` taken first, a backticked key, the key as short as it can be) -> (key, match end).
fn cure_at(t: &[char], i: usize) -> Option<(String, usize)> {
    if i > 0 && is_word(t[i - 1]) == is_word(t[i]) {
        return None;
    }
    let mut j = word_at(t, i, "cure")?;
    if j < t.len() && t[j].eq_ignore_ascii_case(&'s') {
        j += 1;
    }
    let j = spaces(t, j)?;
    let take = |at: usize, w: &str| word_at(t, at, w).and_then(|k| spaces(t, k));
    let mut starts = Vec::new();
    for a in [take(j, "the"), None] {
        let a0 = a.unwrap_or(j);
        for b in [take(a0, "board"), None] {
            let b0 = b.unwrap_or(a0);
            for c in [take(b0, "row"), None] {
                starts.push(c.unwrap_or(b0));
            }
        }
    }
    let ahead = |k: usize| k == t.len() || t[k].is_whitespace() || matches!(t[k], ',' | ';' | '.' | ')');
    for start in starts {
        for tick in [true, false] {
            let k0 = if tick {
                if start < t.len() && t[start] == '\x60' {
                    start + 1
                } else {
                    continue;
                }
            } else {
                start
            };
            let mut end = k0;
            while end < t.len() && is_key_char(t[end]) {
                end += 1;
                if t.get(end) == Some(&'\x60') && ahead(end + 1) {
                    return Some((t[k0..end].iter().collect(), end + 1));
                }
                if ahead(end) {
                    return Some((t[k0..end].iter().collect(), end));
                }
            }
        }
    }
    None
}

/// Every cure the message claims, as `re.finditer` finds them.
fn cure_keys(msg: &str) -> Vec<String> {
    let t: Vec<char> = msg.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < t.len() {
        match cure_at(&t, i) {
            Some((key, end)) => {
                out.push(key);
                i = end.max(i + 1);
            }
            None => i += 1,
        }
    }
    out
}

/// The commit's `Fleet-Seat:` trailer (`^Fleet-Seat:\s*(\S+)\s*$`, multiline): the first line that is
/// the trailer and one word.
fn fleet_seat(msg: &str) -> Option<String> {
    let t: Vec<char> = msg.chars().collect();
    let tag: Vec<char> = "Fleet-Seat:".chars().collect();
    for i in 0..t.len() {
        if !(i == 0 || t[i - 1] == '\n') || t.len() < i + tag.len() || t[i..i + tag.len()] != tag[..] {
            continue;
        }
        let mut j = i + tag.len();
        while j < t.len() && t[j].is_whitespace() {
            j += 1;
        }
        let w0 = j;
        while j < t.len() && !t[j].is_whitespace() {
            j += 1;
        }
        if j == w0 {
            continue;
        }
        let mut k = j;
        let mut ends = k == t.len();
        while k < t.len() && t[k].is_whitespace() {
            if t[k] == '\n' {
                ends = true;
                break;
            }
            k += 1;
        }
        if ends || k == t.len() {
            return Some(t[w0..j].iter().collect());
        }
    }
    None
}

/// [(row key, sha, at, owner)] for commits saying `cures <board row key>`.
pub fn cure_claims(commits: &[Commit], keys: &BTreeSet<String>) -> Vec<(String, String, f64, Option<String>)> {
    let mut out = Vec::new();
    for (sha, at, msg) in commits {
        let seat = fleet_seat(msg);
        for key in cure_keys(msg).into_iter().filter(|k| keys.contains(k)) {
            out.push((key, sha.clone(), *at, seat.clone()));
        }
    }
    out
}

/// (sightings, pending left). `pending` {"<row>@<sha>": {row, sha, before, seen_at, owner, live_at}}; `live_of(sha)` ->
/// true when the live release carries it.
pub fn cure_readings(
    pending: &BTreeMap<String, Value>,
    values: &BTreeMap<String, Value>,
    now: f64,
    settle_s: f64,
    live_of: &dyn Fn(&str) -> bool,
) -> (Vec<Obs>, BTreeMap<String, Value>) {
    let mut seen = Vec::new();
    let mut left = BTreeMap::new();
    for (pkey, p) in pending {
        let Some(pm) = p.as_object() else { continue };
        let sha = pm.get("sha").and_then(Value::as_str).unwrap_or("");
        if !truthy_opt(pm.get("live_at")) {
            let mut p = pm.clone();
            if live_of(sha) {
                p.insert("live_at".into(), num(now));
            }
            left.insert(pkey.clone(), Value::Object(p));
            continue;
        }
        let live_at = pm.get("live_at").and_then(number).unwrap_or(now);
        if now - live_at < settle_s {
            left.insert(pkey.clone(), p.clone());
            continue;
        }
        let row = str_of(pm.get("row"));
        let before = pm.get("before").cloned().unwrap_or(Value::Null);
        let current = values.get(&row).cloned().unwrap_or(Value::Null);
        if py_eq(&current, &before) {
            let shown = match &before {
                Value::Array(a) if !a.is_empty() => a.get(1).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            let ev = format!(
                "{} cures {row}, live since {}, and the row still reads {}",
                sha12(sha),
                crate::seat_passes::clock_day_hm(live_at),
                py_str(&shown)
            );
            let mut g = obs(format!("cure:{row}@{}", sha12(sha)), "cures", num(now), ev);
            g.owner = pm.get("owner").cloned().unwrap_or(Value::Null);
            g.basis = s("the cure commit's Fleet-Seat trailer");
            g.before = Some(before);
            seen.push(g);
        }
    }
    (seen, left)
}

fn second(v: &Value) -> Value {
    v.as_array().and_then(|a| a.get(1)).cloned().unwrap_or(Value::Null)
}

/// {key: closed_by} for open cure threads whose row no longer reads what it read before the cure.
pub fn cure_closes(rows: &Rows, values: &BTreeMap<String, Value>) -> Closes {
    let mut closes = Closes::new();
    for (key, row) in open_of(rows, "cures") {
        let Some(before) = row.get("before").filter(|b| !b.is_null()) else { continue };
        let Some(now) = values.get(&named(key, "cure:")).filter(|v| !v.is_null()) else { continue };
        if !py_eq(now, before) {
            closes.insert(key.clone(), obj(&[("kind", s("moved")), ("from", second(before)), ("to", second(now))]));
        }
    }
    closes
}

/// (sightings, closes) of the ratchet state's verb_history {verb: [status, ...]}.
pub fn verb_readings(history: &Map<String, Value>, flap_changes: i64, settle_runs: i64, at: f64) -> (Vec<Obs>, Closes) {
    let mut seen = Vec::new();
    let mut closes = Closes::new();
    for (verb, hist) in history {
        let Some(hist) = hist.as_array().filter(|h| !h.is_empty()) else { continue };
        let changes = hist.windows(2).filter(|w| !py_eq(&w[0], &w[1])).count() as i64;
        let n = settle_runs.max(0) as usize;
        let tail = if n == 0 { &hist[..] } else { &hist[hist.len().saturating_sub(n)..] };
        if tail.len() as i64 >= settle_runs && tail.iter().all(|v| v.as_str() == Some("ok")) {
            closes.insert(format!("verb:{verb}"), obj(&[("kind", s("settled")), ("value", s(format!("ok x{settle_runs}")))]));
        } else if changes >= flap_changes {
            let runs = hist.iter().map(py_str).collect::<Vec<_>>().join(" ");
            let ev = format!("smoke verb {verb} flapped {changes} times in its last {} runs: {runs}", hist.len());
            seen.push(obs(format!("verb:{verb}"), "verbs", num(at), ev));
        }
    }
    (seen, closes)
}

// -- the record ----------------------------------------------------------------------------------------------------------

fn os_err(path: &Path, e: &std::io::Error) -> String {
    let name = match e.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    };
    format!("{name}: {e}: '{}'", path.display())
}

/// The record, or empty when it is absent. A torn line is skipped.
pub fn read_rows(path: &Path) -> Result<Rows, String> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Rows::new()),
        Err(e) => return Err(os_err(path, &e)),
    };
    let mut rows = Rows::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        if let Ok(Value::Object(m)) = fleetd_infra::json::decode::<Value>(line.as_bytes()) {
            if let Some(Value::String(k)) = m.get("key").filter(|k| truthy_opt(Some(k))) {
                rows.insert(k.clone(), m);
            }
        }
    }
    Ok(rows)
}

fn write_text(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| os_err(dir, &e))?;
    }
    fleetd_infra::fs::replace_atomic(path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 })
        .map_err(|e| format!("OSError: {e:?}: '{}'", path.display()))
}

/// The record rewritten whole, oldest first, one `json.dumps(row, sort_keys=True)` line per thread.
pub fn write_rows(path: &Path, rows: &Rows) -> Result<(), String> {
    let first = |r: &Map<String, Value>| r.get("first_seen").filter(|v| truthy_opt(Some(v))).and_then(number).unwrap_or(0.0);
    let mut sorted: Vec<&Map<String, Value>> = rows.values().collect();
    sorted.sort_by(|a, b| first(a).total_cmp(&first(b)).then_with(|| str_of(a.get("key")).cmp(&str_of(b.get("key")))));
    let text: String = sorted.into_iter().map(|r| dumps(&Value::Object(r.clone())) + "\n").collect();
    write_text(path, &text)
}

/// A JSON document, or the Python exception text its read would raise.
fn read_json(path: &Path) -> Result<Value, String> {
    let bytes = fleetd_infra::fs::read_regular(path).map_err(|e| os_err(path, &e))?;
    let text = String::from_utf8(bytes).map_err(|e| format!("UnicodeDecodeError: {e}"))?;
    fleetd_infra::json::decode::<Value>(text.as_bytes()).map_err(|e| format!("JSONDecodeError: {e}"))
}

/// (rows, new offset): the whole JSON lines appended to `path` past `offset` (None: a first read of the last
/// `first_bytes`). A file shorter than the offset was rotated and is read from its start.
pub fn tail_lines(path: &Path, offset: Option<u64>, first_bytes: u64) -> Result<(Vec<Value>, u64), String> {
    let size = std::fs::metadata(path).map_err(|e| os_err(path, &e))?.len();
    let start = match offset {
        None => size.saturating_sub(first_bytes),
        Some(o) if size < o => 0,
        Some(o) => o,
    };
    let (data, _) = fleetd_infra::fs::read_no_follow(path, size - start, true).map_err(|e| os_err(path, &e))?;
    let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
    let mut lines: Vec<&[u8]> = data[..end].split(|b| *b == b'\n').collect();
    if offset.is_none() && start > 0 && !lines.is_empty() {
        lines.remove(0); // the first line of a mid-file start is partial
    }
    let rows = lines.into_iter().filter_map(|l| fleetd_infra::json::decode::<Value>(l).ok()).collect();
    Ok((rows, start + end as u64))
}

/// A path setting: `{global}` the fleet global dir, `{fleet}` the fleet home, `{fab}` the fab home, `~` expanded.
pub fn expand(raw: &str, global: &Path, fab_home: Option<&Path>) -> PathBuf {
    let g = global.to_string_lossy();
    let fleet = global.parent().map_or(String::new(), |p| p.to_string_lossy().into_owned());
    let fab = fab_home.map_or("-".to_string(), |p| p.to_string_lossy().into_owned());
    let text = raw.replace("{global}", &g).replace("{fleet}", &fleet).replace("{fab}", &fab);
    if text == "~" || text.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(format!("{home}{}", &text[1..]));
        }
    }
    PathBuf::from(text)
}

fn is_hex40(t: &str) -> bool {
    t.len() == 40 && t.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The organ's settings over a state root's flat settings: the flat value, else gen3's default ([`DEFAULTS`]).
pub fn settings_from(values: Map<String, Value>) -> SettingFn {
    Arc::new(move |key: &str| values.get(key).cloned().or_else(|| default_of(key)))
}

/// gen3's shipped default for one of the organ's keys ([`DEFAULTS`]).
fn default_of(key: &str) -> Option<Value> {
    DEFAULTS.iter().find(|(k, _)| *k == key).and_then(|(_, raw)| fleetd_infra::json::decode::<Value>(raw.as_bytes()).ok())
}

/// One look: reads each switched-on source, merges, mentions, writes.
pub struct Looker {
    setting: SettingFn,
    global: PathBuf,
    place: Option<WhereFn>,
    git: Option<GitFn>,
    deliver: Option<DeliverFn>,
}

impl Looker {
    pub fn new(setting: SettingFn, global: PathBuf) -> Self {
        Self { setting, global, place: None, git: None, deliver: None }
    }

    /// Where the git-fed sources read; None reads no keeper record and no commit.
    pub fn with_place(mut self, place: Option<WhereFn>) -> Self {
        self.place = place;
        self
    }

    pub fn with_git(mut self, git: Option<GitFn>) -> Self {
        self.git = git;
        self
    }

    /// The keyed delivery a mention goes through; None mentions nothing.
    pub fn with_deliver(mut self, deliver: Option<DeliverFn>) -> Self {
        self.deliver = deliver;
        self
    }

    fn get(&self, key: &str) -> Option<Value> {
        (self.setting)(key)
    }

    fn on(&self, key: &str) -> bool {
        truthy_opt(self.get(key).as_ref())
    }

    fn float(&self, key: &str) -> Result<f64, String> {
        self.get(key).as_ref().and_then(number).ok_or_else(|| format!("{key} does not read as a number"))
    }

    fn int(&self, key: &str) -> Result<i64, String> {
        self.float(key).map(|f| f.trunc() as i64)
    }

    pub fn path(&self, key: &str) -> Result<PathBuf, String> {
        match self.get(key) {
            Some(Value::String(raw)) => Ok(expand(&raw, &self.global, None)),
            _ => Err(format!("{key} does not read as a path")),
        }
    }

    /// The commits on main past the cursor, oldest first, at most bones.threads.git_first_n, and the tip they were
    /// read to (empty when no git or no checkout is bound, or nothing needed them).
    fn commits(&self, state: &mut Map<String, Value>, need: bool) -> Result<(Vec<Commit>, String), String> {
        let (Some(git), Some(place)) = (self.git.as_ref(), self.place.as_ref()) else {
            return Ok((Vec::new(), String::new()));
        };
        if !need {
            return Ok((Vec::new(), String::new()));
        }
        let place = place().map_err(|e| format!("RuntimeError: {e}"))?;
        let trunk = if place.trunk_ref.is_empty() { "origin/main".to_string() } else { place.trunk_ref.clone() };
        if trunk.starts_with('-') {
            return Err(format!("RuntimeError: invalid trunk ref {trunk:?}"));
        }
        let tip = git(&place.repo, &["rev-parse", "--verify", &trunk]).map_err(|e| format!("RuntimeError: {e}"))?;
        let tip = tip.trim().to_string();
        if tip.is_empty() || tip.starts_with('-') {
            return Err(format!("RuntimeError: invalid trunk tip {tip:?}"));
        }
        let cursor = state
            .get("cursor")
            .filter(|c| truthy_opt(Some(c)))
            .map(py_str)
            .filter(|c| !c.is_empty() && !c.starts_with('-'));
        // The tip is rev-parsed before this, so a look with no new commit still hands back the tip the stranded probe
        // reads `<row sha>..<tip>` from (task/13534): the cursor is a speed, not a fence.
        if cursor.as_deref() == Some(tip.as_str()) {
            return Ok((Vec::new(), tip));
        }
        let n = self.int("bones.threads.git_first_n")?.to_string();
        let fmt = "--format=%H%x1f%ct%x1f%B%x1e";
        let range = cursor.as_ref().map_or(tip.clone(), |c| format!("{c}..{tip}"));
        let out = match git(&place.repo, &["log", "-n", &n, fmt, &range]) {
            Ok(out) => out,
            // a cursor main no longer holds: read the newest n
            Err(_) => git(&place.repo, &["log", "-n", &n, fmt, &tip]).map_err(|e| format!("RuntimeError: {e}"))?,
        };
        state.insert("cursor".into(), s(tip.clone()));
        let mut got = Vec::new();
        for rec in out.split('\x1e') {
            let parts: Vec<&str> = rec.trim_matches('\n').split('\x1f').collect();
            if parts.len() == 3 && !parts[0].is_empty() {
                if let Ok(at) = parts[1].trim().parse::<f64>() {
                    got.push((parts[0].to_string(), at, parts[2].to_string()));
                }
            }
        }
        got.reverse();
        Ok((got, tip))
    }

    /// Closes the open per-test flake rows a commit that landed BEFORE the cursor names (task/13534). The cursor range
    /// above only ever sees commits newer than the cursor, so a row written after its cure had already gone by could
    /// never close. Each row carries the sha it was red at, so the cure is bounded: `<row sha>..<tip>`, scoped to the
    /// test's own file, searched for its full id, Class.method or bare name. Each row's `flake_probe` cursor keeps later
    /// looks to the commits new since the last look, so the walk is paid once per row, not every look. A row whose
    /// curing commit never landed stays open. `tip` empty (no git or no checkout) closes nothing.
    fn stranded(&self, state: &mut Map<String, Value>, rows: &Rows, tip: &str) -> Result<Closes, String> {
        let mut closes = Closes::new();
        if tip.is_empty() {
            return Ok(closes);
        }
        let (Some(git), Some(place)) = (self.git.as_ref(), self.place.as_ref()) else { return Ok(closes) };
        let place = place().map_err(|e| format!("RuntimeError: {e}"))?;
        let mut probes: BTreeMap<String, Value> = match state.get("flake_probe") {
            Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            _ => BTreeMap::new(),
        };
        let mut seen_keys = BTreeSet::new();
        for (key, _) in open_of(rows, "flakes").filter(|(k, _)| k.starts_with("flake:")) {
            let Some((test, sha)) = flake_id(key) else { continue };
            if sha == tip {
                continue;
            }
            seen_keys.insert(key.clone());
            // The row's own red sha is the floor; a probe already past it reads only the commits new since.
            let since = probes
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| *s != sha)
                .map_or_else(|| sha.clone(), ToString::to_string);
            if since == tip {
                continue;
            }
            // A probe that cannot read leaves the row open (a git timeout is no reading), never a wrong close.
            if let Ok(found) = stranded_commits(git, &place.repo, &since, tip, &test) {
                if let Some((csha, _, _)) = found.into_iter().next() {
                    closes.insert(
                        key.clone(),
                        obj(&[("kind", s("sha")), ("sha", s(csha)), ("how", s("a commit on main names the test"))]),
                    );
                }
                probes.insert(key.clone(), s(tip));
            }
        }
        probes.retain(|k, _| seen_keys.contains(k));
        state.insert("flake_probe".into(), Value::Object(probes.into_iter().collect()));
        Ok(closes)
    }

    fn live_of(&self, sha: &str) -> bool {
        let Ok(link) = self.path("bones.threads.release_link") else { return false };
        // os.path.realpath: the link's target even when that target is gone (a release dir swept under a live link).
        let real = std::fs::canonicalize(&link).or_else(|_| std::fs::read_link(&link).map(|t| link.join(t))).unwrap_or(link);
        let release = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (Some(git), Some(place)) = (self.git.as_ref(), self.place.as_ref()) else { return false };
        if !is_hex40(&release) || sha.is_empty() || sha.starts_with('-') {
            return false;
        }
        match place() {
            Ok(p) => git(&p.repo, &["merge-base", "--is-ancestor", sha, &release]).is_ok(),
            Err(_) => false,
        }
    }

    /// One look at `now` -> the record as written.
    pub fn look(&self, now: f64) -> Result<Rows, String> {
        let path = self.path("bones.threads.path")?;
        let state_path = PathBuf::from(format!("{}.state.json", path.display()));
        let mut state = match read_json(&state_path) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let mut rows = read_rows(&path)?;
        let mut seen: Vec<Obs> = Vec::new();
        let mut closes = Closes::new();
        let mut status = Map::new();
        let nowv = num(now);
        let unread = |seen: &mut Vec<Obs>, status: &mut Map<String, Value>, source: &str, why: String| {
            seen.push(obs(format!("unread:{source}"), "unread", nowv.clone(), format!("the {source} source did not read: {why}")));
            status.insert(source.into(), obj(&[("state", s("unread")), ("why", s(why)), ("at", nowv.clone())]));
        };
        let read_ok = |closes: &mut Closes, status: &mut Map<String, Value>, source: &str, note: String| {
            closes.insert(format!("unread:{source}"), obj(&[("kind", s("read")), ("at", nowv.clone())]));
            status.insert(source.into(), obj(&[("state", s("read")), ("why", s(note)), ("at", nowv.clone())]));
        };

        let board_configured = self
            .get("bones.threads.board_path")
            .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
            .unwrap_or(false);
        let mut board_doc = None;
        if board_configured && (self.on("bones.threads.board") || self.on("bones.threads.cures")) {
            match self.path("bones.threads.board_path").and_then(|p| read_json(&p)) {
                Ok(doc) => board_doc = Some(doc),
                Err(why) => {
                    if self.on("bones.threads.board") {
                        unread(&mut seen, &mut status, "board", why);
                    }
                }
            }
        }
        if let (true, true, Some(doc)) = (board_configured, self.on("bones.threads.board"), board_doc.as_ref()) {
            let (got, shut) =
                board_readings(doc, now, self.float("bones.threads.board_stale_s")?, self.float("bones.threads.board_data_stale_s")?);
            seen.extend(got);
            closes.extend(shut);
            let n = doc.get("rows").and_then(Value::as_array).map_or(0, Vec::len);
            read_ok(&mut closes, &mut status, "board", format!("{n} rows"));
        }

        let values = board_doc.as_ref().map(board_values).unwrap_or_default();
        let need_git = (self.on("bones.threads.cures") && !values.is_empty())
            || (self.on("bones.threads.flakes") && open_of(&rows, "flakes").next().is_some());
        let (commits, tip) = match self.commits(&mut state, need_git) {
            Ok((c, tip)) => {
                if need_git {
                    read_ok(&mut closes, &mut status, "git", format!("{} new commits on main", c.len()));
                }
                (c, tip)
            }
            Err(why) => {
                unread(&mut seen, &mut status, "git", why);
                (Vec::new(), String::new())
            }
        };

        if self.on("bones.threads.flakes") {
            match self.stranded(&mut state, &rows, &tip) {
                Ok(shut) => closes.extend(shut),
                Err(why) => unread(&mut seen, &mut status, "git", why),
            }
            match self.flakes(&mut state, &mut rows, &commits, now) {
                Ok((got, shut)) => {
                    seen.extend(got);
                    closes.extend(shut);
                    read_ok(&mut closes, &mut status, "flakes", String::new());
                }
                Err(why) => unread(&mut seen, &mut status, "flakes", why),
            }
        }

        if board_configured && self.on("bones.threads.cures") {
            if board_doc.is_none() {
                unread(&mut seen, &mut status, "cures", "no board document to read a cure's row from".into());
            } else {
                let mut pending: BTreeMap<String, Value> = match state.get("cures") {
                    Some(Value::Object(m)) => m.clone().into_iter().collect(),
                    _ => BTreeMap::new(),
                };
                let keys: BTreeSet<String> = values.keys().cloned().collect();
                for (row, sha, _at, owner) in cure_claims(&commits, &keys) {
                    pending.entry(format!("{row}@{sha}")).or_insert_with(|| {
                        obj(&[
                            ("row", s(row.clone())),
                            ("sha", s(sha.clone())),
                            ("before", values.get(&row).cloned().unwrap_or(Value::Null)),
                            ("seen_at", nowv.clone()),
                            ("owner", owner.map_or(Value::Null, s)),
                            ("live_at", Value::Null),
                        ])
                    });
                }
                let settle = self.float("bones.threads.cure_settle_s")?;
                let (got, left) = cure_readings(&pending, &values, now, settle, &|sha| self.live_of(sha));
                let n = left.len();
                state.insert("cures".into(), Value::Object(left.into_iter().collect()));
                seen.extend(got);
                closes.extend(cure_closes(&rows, &values));
                read_ok(&mut closes, &mut status, "cures", format!("{n} cure claims waiting to go live or settle"));
            }
        }

        if self.on("bones.threads.verbs") {
            match self.verbs() {
                Ok((got, shut, n)) => {
                    seen.extend(got);
                    closes.extend(shut);
                    read_ok(&mut closes, &mut status, "verbs", format!("{n} verbs"));
                }
                Err(why) => unread(&mut seen, &mut status, "verbs", why),
            }
        }

        for source in SOURCES {
            if !self.on(&format!("bones.threads.{source}")) {
                status.insert(
                    source.into(),
                    obj(&[("state", s("off")), ("why", s(format!("bones.threads.{source} is off"))), ("at", nowv.clone())]),
                );
                closes.insert(format!("unread:{source}"), obj(&[("kind", s("read")), ("why", s("switched off")), ("at", nowv.clone())]));
            }
        }

        // A historical record past the horizon opens nothing: the organ is about anomalies a seat can still pull, and a
        // first look over a three-week ledger would bury today's threads under ones whose evidence has aged out.
        let horizon = now - self.float("bones.threads.history_horizon_s")?;
        seen.retain(|g| {
            LIVE.contains(&g.source.as_str())
                || rows.contains_key(&g.key)
                || number(&g.at).filter(|a| *a != 0.0).unwrap_or(now) >= horizon
        });
        let owners = owner_map(self.get("bones.threads.owners").as_ref());
        let mut new = merge(&rows, &seen, &closes, now, &owners, self.float("bones.threads.closed_keep_s")?);
        for (key, row) in new.iter_mut() {
            let closer = closes_on(key, &str_of(row.get("source")));
            row.insert("closes_on".into(), s(closer));
        }
        self.mention(&mut new, now)?;
        write_rows(&path, &new)?;
        state.insert("sources".into(), Value::Object(status));
        state.insert("look_at".into(), nowv.clone());
        write_text(&state_path, &dumps(&Value::Object(state)))?;
        Ok(new)
    }

    fn flakes(&self, state: &mut Map<String, Value>, rows: &mut Rows, commits: &[Commit], now: f64) -> Result<(Vec<Obs>, Closes), String> {
        let Some(place) = self.place.as_ref() else {
            return Err("LookupError: no measured checkout is bound, so no keeper record is named".into());
        };
        let record = place().map_err(|e| format!("RuntimeError: {e}"))?.keeper_record;
        let keeper = read_json(&record)?;
        let mut flaked = Vec::new();
        let fpath = record.parent().map_or_else(|| PathBuf::from("flakes.jsonl"), |d| d.join("flakes.jsonl"));
        if fpath.exists() {
            let offset = state.get("flakes_offset").and_then(number).map(|f| f.max(0.0) as u64);
            let (got, end) = tail_lines(&fpath, offset, self.int("bones.threads.tail_first_bytes")?.max(0) as u64)?;
            state.insert("flakes_offset".into(), Value::from(end));
            flaked = got;
        }
        let index = flake_index(&keeper, &flaked, rows, now)?;
        let (seen, live) = flake_readings(&keeper, &flaked, now, index.as_ref())?;
        let mut closes = flake_closes(rows, commits);
        if let Some(ix) = index.as_ref() {
            fold(rows, ix, now);
            for (key, _) in open_of(rows, "flakes").filter(|(k, _)| k.starts_with(CONTENTION) && !live.contains(*k)) {
                closes.insert(
                    key.clone(),
                    obj(&[("kind", s("quiet")), ("how", s("the keeper's flake window holds no contention sighting of it"))]),
                );
            }
        }
        Ok((seen, closes))
    }

    fn verbs(&self) -> Result<(Vec<Obs>, Closes, usize), String> {
        let rpath = self.path("bones.threads.ratchet_path")?;
        let doc = read_json(&rpath)?;
        let empty = Map::new();
        let doc = as_dict(Some(&doc), &empty)?;
        let history = as_dict(doc.get("verb_history"), &empty)?;
        let mtime = std::fs::metadata(&rpath)
            .and_then(|m| m.modified())
            .map_err(|e| os_err(&rpath, &e))?
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        let (got, shut) = verb_readings(
            history,
            self.int("bones.threads.flap_changes")?,
            self.int("bones.threads.flap_settle_runs")?,
            mtime,
        );
        Ok((got, shut, history.len()))
    }

    /// One delivery per owned open thread past the age bar, recorded in mentioned_at; never a second.
    fn mention(&self, rows: &mut Rows, now: f64) -> Result<(), String> {
        let Some(deliver) = self.deliver.as_ref() else { return Ok(()) };
        if !self.on("bones.threads.mention") {
            return Ok(());
        }
        let bar = self.float("bones.threads.age_bar_s")?;
        let budget = self.int("bones.threads.mentions_per_look")?.max(0) as usize;
        let first = |r: &Map<String, Value>| r.get("first_seen").and_then(number).unwrap_or(now);
        let mut due: Vec<(f64, String)> = rows
            .iter()
            .filter(|(_, r)| {
                state_of(r) == Some(OPEN) && !truthy_opt(r.get("mentioned_at")) && !is_unowned(r.get("owner")) && now - first(r) >= bar
            })
            .map(|(k, r)| (first(r), k.clone()))
            .collect();
        due.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, key) in due.into_iter().take(budget) {
            let Some(row) = rows.get_mut(&key) else { continue };
            let text = page(&key, row, now);
            if deliver(&str_of(row.get("owner")), &text, &format!("{MENTION_PREFIX}{key}")).is_ok() {
                row.insert("mentioned_at".into(), num(now));
            }
        }
        Ok(())
    }
}

/// The page a loose thread's owner is delivered once: what is open, whose and why, the reading that closes it (gen3
/// 408f7b6d7626: a page that said only "a reading" left its owner nothing to do but note it, and a note never closes),
/// and the read that lists the owner's open threads.
pub fn page(key: &str, row: &Map<String, Value>, now: f64) -> String {
    let first = row.get("first_seen").and_then(number).unwrap_or(now);
    format!(
        "[loose thread] {key} has been open {} and is yours ({}): {}. It closes only on a reading, never a note: {}. \
         Yours open: fleet q threads --owner {}",
        pk_span(now - first),
        str_of(row.get("owner_basis")),
        str_of(row.get("evidence")),
        closes_on(key, &str_of(row.get("source"))),
        str_of(row.get("owner")),
    )
}

// -- the verb ------------------------------------------------------------------------------------------------------------

/// `fleet q threads` lines over the record.
pub fn serve(rows: &Rows, state: &Map<String, Value>, args: &[String], now: f64, path: &Path) -> Vec<String> {
    let owner = args.iter().position(|a| a == "--owner").and_then(|i| args.get(i + 1)).cloned();
    let all = args.iter().any(|a| a == "--all");
    let first = |r: &Map<String, Value>| r.get("first_seen").filter(|v| truthy_opt(Some(v))).and_then(number).unwrap_or(0.0);
    let mut ordered: Vec<&Map<String, Value>> = rows.values().collect();
    ordered.sort_by(|a, b| first(a).total_cmp(&first(b)).then_with(|| str_of(a.get("key")).cmp(&str_of(b.get("key")))));
    let mut shown: Vec<Map<String, Value>> = ordered
        .iter()
        .filter(|r| (all || state_of(r) == Some(OPEN)) && owner.as_ref().is_none_or(|o| r.get("owner").and_then(Value::as_str) == Some(o)))
        .map(|r| (*r).clone())
        .collect();
    shown.sort_by_key(|r| state_of(r) != Some(OPEN));
    for r in shown.iter_mut() {
        let age = if state_of(r) == Some(OPEN) {
            Value::from((now - r.get("first_seen").and_then(number).unwrap_or(now)).max(0.0) as i64)
        } else {
            Value::Null
        };
        r.insert("age_s".into(), age);
    }
    let sources = match state.get("sources") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    if args.iter().any(|a| a == "--json") {
        let doc = obj(&[
            ("threads", Value::Array(shown.into_iter().map(Value::Object).collect())),
            ("sources", Value::Object(sources)),
            ("look_at", state.get("look_at").cloned().unwrap_or(Value::Null)),
            ("path", s(path.display().to_string())),
        ]);
        return vec![dumps(&doc)];
    }
    let opened: Vec<&Map<String, Value>> = rows.values().filter(|r| state_of(r) == Some(OPEN)).collect();
    let unowned = opened.iter().filter(|r| is_unowned(r.get("owner"))).count();
    let oldest = opened.iter().map(|r| now - r.get("first_seen").and_then(number).unwrap_or(now)).reduce(f64::max);
    let look = state.get("look_at").filter(|v| truthy_opt(Some(v))).and_then(number);
    let mut lines = vec![format!(
        "loose threads: {} open, {unowned} UNOWNED{}; last look {}; {}",
        opened.len(),
        oldest.map_or(String::new(), |o| format!(", oldest {}", pk_span(o))),
        look.map_or("UNKNOWN".to_string(), |l| format!("{} ago", pk_span(now - l))),
        path.display()
    )];
    let mut names: Vec<&str> = SOURCES.to_vec();
    if sources.contains_key("git") {
        names.push("git");
    }
    let parts: Vec<String> = names
        .iter()
        .map(|name| {
            let src = sources.get(*name).and_then(Value::as_object);
            let st = src.and_then(|m| m.get("state")).map_or("UNKNOWN".to_string(), py_str);
            let why = src.and_then(|m| m.get("why")).filter(|w| truthy_opt(Some(w)));
            format!("{name} {st}{}", why.map_or(String::new(), |w| format!(" ({})", py_str(w))))
        })
        .collect();
    lines.push(format!("  sources: {}", parts.join("; ")));
    for r in &shown {
        let open = state_of(r) == Some(OPEN);
        let age = if open { pk_span(r.get("age_s").and_then(number).unwrap_or(0.0)) } else { "closed".into() };
        let who = or(r.get("owner"), s(UNOWNED));
        let who = if who.as_str() == Some(UNOWNED) { "UNOWNED!".to_string() } else { py_str(&who) };
        let closed = if open {
            r.get("closes_on").filter(|c| truthy_opt(Some(c))).map_or(String::new(), |c| format!("  closes on: {}", py_str(c)))
        } else {
            format!("  closed by {}", dumps(r.get("closed_by").unwrap_or(&Value::Null)))
        };
        lines.push(format!(
            "  {age:<7} {who:<30} {}: {}{}{closed}",
            str_of(r.get("key")),
            str_of(r.get("evidence")),
            if truthy_opt(r.get("mentioned_at")) { "  [mentioned]" } else { "" },
        ));
    }
    lines
}

/// The read: `fleet q threads [--json] [--owner SEAT] [--all]` over the record the look writes.
pub fn read(setting: &dyn Fn(&str) -> Option<Value>, global: &Path, fab_home: Option<&Path>, args: &[String], now: f64) -> Vec<String> {
    let path = match setting("bones.threads.path") {
        Some(Value::String(raw)) => expand(&raw, global, fab_home),
        _ => return vec!["loose threads: UNKNOWN: bones.threads.path does not read as a path".into()],
    };
    if !path.exists() {
        return vec![format!(
            "loose threads: UNKNOWN: {} is not written yet (a look runs every {}s)",
            path.display(),
            str_of(setting("bones.threads.look_s").as_ref())
        )];
    }
    let state = match read_json(Path::new(&format!("{}.state.json", path.display()))) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    match read_rows(&path) {
        Ok(rows) => serve(&rows, &state, args, now, &path),
        Err(e) => vec![format!("fleet q threads: {e}")],
    }
}

fn secs(t: std::time::SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// The look as the `threads` projection on the bones clock: a run looks and holds its next deadline
/// `bones.threads.look_s` out; a query reads the record.
pub struct Threads {
    looker: Looker,
}

impl Threads {
    pub fn new(looker: Looker) -> Self {
        Self { looker }
    }

    /// An unreadable cadence still looks, at the catalog's shipped 300 s, and the look itself names the bad key.
    fn look_s(&self) -> Duration {
        crate::clock::safe_duration_secs(self.looker.float("bones.threads.look_s").unwrap_or(300.0).max(1.0))
    }
}

impl Body for Threads {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(self.look_s());
        match self.looker.look(secs(ctx.now)) {
            Ok(_) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let now = secs(std::time::SystemTime::now());
        Some(read(&*self.looker.setting, &self.looker.global, None, args, now))
    }
}

/// Mount the loose threads on `bones` as the `threads` projection (duty 5), its one mention per thread delivered through
/// `deliver` (duty 9's DM lane). `place` and `git` feed the flakes and cures sources; a front that binds none reads
/// flakes as unread, naming why.
pub fn mount(bones: &Bones, deliver: Option<DeliverFn>, place: Option<WhereFn>, git: Option<GitFn>) -> Result<(), String> {
    // Each key is read from settings.json when the look asks for it, never once at start: gen3's resident reads the
    // fleet settings per key (fleetd-bin main.rs `threads_source`, cli_q.rs `release_setting_key`), so a change takes at
    // the next look and the next `fleet q threads`.
    let root = bones.state_root().to_path_buf();
    let setting: SettingFn =
        Arc::new(move |key: &str| crate::settings::file_values(&root).remove(key).or_else(|| default_of(key)));
    let looker = Looker::new(setting, bones.state_root().to_path_buf()).with_place(place).with_git(git).with_deliver(deliver);
    let body = Threads::new(looker);
    let first = body.look_s();
    bones.project(
        "threads",
        5,
        Mount {
            inputs: Vec::new(),
            due_in: Some(first),
            at_start: true,
            doc: "loose threads: anomalies open, aged and owned until a reading closes them".into(),
            body: Box::new(body),
        },
    )
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_flake_keys_cure_is_bounded_and_file_scoped() {
        // The test file an id sits in, so a bare fn name can be searched inside it alone.
        assert_eq!(test_file("tests.fleetd.test_a.Case.test_one").as_deref(), Some("tests/fleetd/test_a.py"));
        assert_eq!(test_file("tests.fabd.test_b").as_deref(), Some("tests/fabd/test_b.py"));
        assert_eq!(test_file("single"), None);
        // The strong names a commit may use anywhere.
        let names = test_names("tests.fleetd.test_a.Case.test_one");
        assert!(names.contains("tests.fleetd.test_a.Case.test_one"));
        assert!(names.contains("Case.test_one"));
        assert!(!names.contains("test_one"), "the bare fn is added only inside the test's file, by stranded_commits");
    }

    struct ScratchDir(PathBuf);
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn look_s_does_not_panic_on_huge_setting() {
        let mut vals = Map::new();
        vals.insert("bones.threads.look_s".to_owned(), json!(1e30));
        let threads = Threads::new(Looker::new(settings_from(vals), PathBuf::from("/tmp")));
        assert!(threads.look_s() > Duration::ZERO);
    }

    #[test]
    fn commits_and_live_of_reject_dash_prefixed_git_option_injection() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
        let seen_git = Arc::clone(&seen);
        let tip_ret = "a".repeat(40);
        let git: GitFn = Arc::new(move |_repo, args| {
            seen_git.lock().unwrap().push(args.iter().map(|s| (*s).to_owned()).collect());
            match args.first().copied() {
                Some("rev-parse") => Ok(format!("{tip_ret}\n")),
                Some("log" | "merge-base") => Ok(String::new()),
                _ => Err("unexpected".to_owned()),
            }
        });
        let place: WhereFn = Arc::new(|| {
            Ok(Place {
                repo: PathBuf::from("/fake/repo"),
                trunk_ref: "origin/main".to_owned(),
                keeper_record: PathBuf::from("/fake/keeper"),
            })
        });
        let dir = std::env::temp_dir().join(format!("fleetd-bones-threads-opt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = ScratchDir(dir.clone());
        let rel_target = dir.join("b".repeat(40));
        std::fs::create_dir_all(&rel_target).unwrap();
        let rel_link = dir.join("current");
        std::os::unix::fs::symlink(&rel_target, &rel_link).unwrap();

        let mut vals = Map::new();
        vals.insert(
            "bones.threads.release_link".to_owned(),
            json!(rel_link.to_string_lossy()),
        );
        let looker = Looker::new(settings_from(vals), dir)
            .with_place(Some(place))
            .with_git(Some(git));

        let mut state = Map::new();
        state.insert("cursor".to_owned(), json!("--output=/tmp/injected"));
        let _ = looker.commits(&mut state, true).unwrap();
        assert!(
            !looker.live_of("--all"),
            "dash-prefixed sha must not be passed to git merge-base"
        );
        let calls = seen.lock().unwrap();
        assert!(
            calls.iter().all(|argv| !argv.iter().any(|a| a.starts_with("--output=") || a == "--all")),
            "git must never receive dash-prefixed option-injection arguments: {calls:?}"
        );
    }

    #[test]
    fn unset_board_path_skips_board_and_cures_without_unread_threads() {
        let dir = std::env::temp_dir().join(format!("fleetd-bones-threads-board-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let _guard = ScratchDir(dir.clone());

        // Arm 1: empty board_path (shipped default) skips board & cures with zero unread threads.
        let mut vals = Map::new();
        vals.insert("bones.threads.flakes".into(), json!(false));
        vals.insert("bones.threads.verbs".into(), json!(false));
        let looker = Looker::new(settings_from(vals), dir.clone());
        let report = looker.look(1_796_000_000.0).unwrap();
        let rows = read_rows(&dir.join(".state/loose-threads.jsonl")).unwrap();
        assert!(!rows.contains_key("unread:board"), "unset board_path must not open unread:board: {report:?}");
        assert!(!rows.contains_key("unread:cures"), "unset board_path must not open unread:cures: {report:?}");

        // Arm 2: configured non-empty missing board_path still reports unread:board and unread:cures.
        let mut vals2 = Map::new();
        vals2.insert("bones.threads.board_path".into(), json!(dir.join("missing-board.json").to_string_lossy()));
        vals2.insert("bones.threads.flakes".into(), json!(false));
        vals2.insert("bones.threads.verbs".into(), json!(false));
        let looker2 = Looker::new(settings_from(vals2), dir.clone());
        let _ = looker2.look(1_796_000_010.0).unwrap();
        let rows2 = read_rows(&dir.join(".state/loose-threads.jsonl")).unwrap();
        assert!(rows2.contains_key("unread:board"), "configured missing board_path must report unread:board");
        assert!(rows2.contains_key("unread:cures"), "configured missing board_path must report unread:cures");
    }
}
