
use crate::backing::{PageData, SourceReport};
use crate::settings::ConsoleSettings;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub type LocalOp = Arc<dyn Fn(&str, Map<String, Value>) -> Result<Value, String> + Send + Sync>;

pub type SettingsRead = Arc<dyn Fn(&str, &str, usize) -> Result<Value, String> + Send + Sync>;

#[derive(Clone, Debug)]
pub(crate) struct BoardRead {
    /// The held board document, shared: a warm draw reads it without cloning the whole JSON tree.
    pub(crate) doc: Arc<Value>,
    /// `Some(age)` when served from the held cache; `None` when read synchronously on this draw.
    pub(crate) held_age: Option<Duration>,
}

struct BoardColdFlight {
    result: Mutex<Option<Result<Arc<Value>, String>>>,
    cond: Condvar,
}

impl BoardColdFlight {
    fn new() -> Self {
        Self { result: Mutex::new(None), cond: Condvar::new() }
    }

    fn finish(&self, outcome: Result<Arc<Value>, String>) {
        let mut res = self.result.lock().unwrap_or_else(|p| p.into_inner());
        if res.is_none() {
            *res = Some(outcome);
            self.cond.notify_all();
        }
    }

    fn wait(&self) -> Result<Arc<Value>, String> {
        let mut res = self.result.lock().unwrap_or_else(|p| p.into_inner());
        while res.is_none() {
            res = self.cond.wait(res).unwrap_or_else(|p| p.into_inner());
        }
        res.clone().unwrap_or_else(|| Err("capacity board read aborted".into()))
    }
}

/// How long a held board still tells what an agent's helper places do now.
const BOARD_TOLD_S: f64 = 300.0;
/// How many of the ask's own ttl windows a held board may age past before it is no longer told as fresh: a draw asking for
/// a board fresher than `ttl_s` is refused a board older than twice that ask. Twice, not once, because the ask's window is
/// already spent when the board is a second older than it; one would refuse a board the ask itself still allows.
const BOARD_STALE_TIMES: f64 = 2.0;
const BEING_READ: &str = "they are being read now";

/// Each agent's `free_places` on a board (fleetd-planner board.rs), under its name.
pub(crate) fn free_places(board: &Value) -> Map<String, Value> {
    board["projects"].as_object().into_iter().flatten().flat_map(|(_, p)| p["seats"].as_array().into_iter().flatten())
        .filter_map(|r| Some((r["seat"].as_str()?.to_owned(), r.get("free_places")?.clone()))).collect()
}

#[derive(Default)]
struct BoardCacheState {
    cached: Option<(Instant, Arc<Value>)>,
    /// Why the last read gave no board, for a draw that does not wait for one.
    failed: Option<String>,
    filling: bool,
    cold_flight: Option<Arc<BoardColdFlight>>,
}

/// Bounded 1-entry stale-while-revalidate cache for `fleet capacity board --json --all`, scoped to
/// one `LiveSources` / `Console` instance so isolated tests never share state.
///
/// Matches `PageCache` SWR semantics: once a board is held, warm draws past `ttl` immediately serve
/// the held board (with its exact `held_age`) and trigger at most one off-request refresh so warm
/// `/pulse`, `/quota`, and `/plan` draws never block synchronously on `fleet capacity board`.
/// Concurrent cold misses coalesce onto one in-flight read; a failed background refresh drops the
/// held board so the next draw reads synchronously and surfaces `UNKNOWN` with the exact reason.
#[derive(Clone)]
pub struct BoardCache {
    state: Arc<Mutex<BoardCacheState>>,
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl Default for BoardCache {
    fn default() -> Self {
        Self::with_clock(Arc::new(Instant::now))
    }
}

impl BoardCache {
    /// Board cache reading elapsed age from `now` (`Default` uses `Instant::now`).
    pub fn with_clock(now: Arc<dyn Fn() -> Instant + Send + Sync>) -> Self {
        Self { state: Arc::new(Mutex::new(BoardCacheState::default())), now }
    }

    /// The board as held, for a page that must not wait for it: past `ttl_s` it is read again behind the draw, and until one
    /// is held the answer is why there is none. One held longer than [`BOARD_TOLD_S`] tells no more what an agent does now.
    pub(crate) fn beside(&self, op: Option<&LocalOp>, ttl_s: f64) -> Result<Arc<Value>, String> {
        let Some(op) = op else { return Err("the list that shares out helpers is not bound to this console".into()) };
        if ttl_s <= 0.0 || self.state.lock().unwrap_or_else(|p| p.into_inner()).cached.is_some() {
            let read = self.get_or_refresh(op, ttl_s)?;
            return if read.held_age.is_some_and(|age| age.as_secs_f64() > BOARD_TOLD_S.max(ttl_s * BOARD_STALE_TIMES)) { Err(BEING_READ.into()) } else { Ok(read.doc) };
        }
        let failed = {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if guard.cold_flight.is_some() { return Err(guard.failed.clone().unwrap_or_else(|| BEING_READ.into())); }
            guard.failed.clone()
        };
        let (cache, op) = (self.clone(), Arc::clone(op));
        let _ = std::thread::Builder::new().name("console-cap-board".into())
            .spawn(move || fleetd_infra::dutyio::fold("console-cap-board", || cache.get_or_refresh(&op, ttl_s)));
        Err(failed.unwrap_or_else(|| BEING_READ.into()))
    }

    /// The held board where one is fresh enough to tell of now; it asks for no reading.
    pub(crate) fn held(&self) -> Option<Arc<Value>> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.cached.as_ref().filter(|(at, _)| (self.now)().saturating_duration_since(*at).as_secs_f64() <= BOARD_TOLD_S).map(|(_, doc)| Arc::clone(doc))
    }

    pub(crate) fn get_or_refresh(&self, op: &LocalOp, ttl_s: f64) -> Result<BoardRead, String> {
        let Ok(ttl) = Duration::try_from_secs_f64(ttl_s) else {
            return capacity_board_doc(op).map(|doc| BoardRead { doc: Arc::new(doc), held_age: None });
        };
        if ttl.is_zero() {
            return capacity_board_doc(op).map(|doc| BoardRead { doc: Arc::new(doc), held_age: None });
        }
        let flight = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((at, doc)) = &guard.cached {
                let age = (self.now)().saturating_duration_since(*at);
                let stale = age >= ttl;
                let out = doc.clone();
                let need_bg = stale && !guard.filling;
                if need_bg {
                    guard.filling = true;
                }
                drop(guard);
                if need_bg {
                    let cache = self.clone();
                    let op = Arc::clone(op);
                    let spawned = std::thread::Builder::new()
                        .name("console-cap-board".into())
                        .spawn(move || {
                            struct FillGuard(BoardCache);
                            impl Drop for FillGuard {
                                fn drop(&mut self) {
                                    let mut g = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                                    g.filling = false;
                                }
                            }
                            let _guard = FillGuard(cache.clone());
                            match fleetd_infra::dutyio::fold("console-cap-board", || capacity_board_doc(&op)) {
                                Ok(fresh) => {
                                    let mut g = cache.state.lock().unwrap_or_else(|p| p.into_inner());
                                    g.cached = Some(((cache.now)(), Arc::new(fresh)));
                                }
                                Err(why) => {
                                    // Drop the stale board when refresh fails so the next draw
                                    // reads synchronously and surfaces UNKNOWN with the reason.
                                    let mut g = cache.state.lock().unwrap_or_else(|p| p.into_inner());
                                    (g.cached, g.failed) = (None, Some(why));
                                }
                            }
                        });
                    if spawned.is_err() {
                        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        g.filling = false;
                    }
                }
                return Ok(BoardRead { doc: out, held_age: Some(age) });
            }
            if let Some(existing) = guard.cold_flight.clone() {
                drop(guard);
                return existing.wait().map(|doc| BoardRead { doc, held_age: None });
            }
            let created = Arc::new(BoardColdFlight::new());
            guard.cold_flight = Some(Arc::clone(&created));
            created
        };

        struct ColdFlightGuard {
            cache: BoardCache,
            flight: Arc<BoardColdFlight>,
            done: bool,
        }
        impl Drop for ColdFlightGuard {
            fn drop(&mut self) {
                if !self.done {
                    let mut g = self.cache.state.lock().unwrap_or_else(|p| p.into_inner());
                    if g.cold_flight.as_ref().is_some_and(|f| Arc::ptr_eq(f, &self.flight)) {
                        g.cold_flight = None;
                    }
                    drop(g);
                    self.flight.finish(Err("capacity board read aborted".into()));
                }
            }
        }
        let mut cold_guard = ColdFlightGuard { cache: self.clone(), flight: Arc::clone(&flight), done: false };
        let res = capacity_board_doc(op).map(Arc::new);
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            match &res {
                Ok(fresh) => guard.cached = Some(((self.now)(), fresh.clone())),
                Err(why) => (guard.cached, guard.failed) = (None, Some(why.clone())),
            }
            if guard.cold_flight.as_ref().is_some_and(|f| Arc::ptr_eq(f, &flight)) {
                guard.cold_flight = None;
            }
        }
        cold_guard.done = true;
        flight.finish(res.clone());
        res.map(|doc| BoardRead { doc, held_age: None })
    }
}

pub type OwnerVerb = Arc<dyn Fn(&[&str]) -> Option<(i64, String)> + Send + Sync>;

/// What the front's composition binds; an unbound one falls back to the backing store in standalone tests.
#[derive(Clone, Default)]
pub struct LiveSources {
    pub op: Option<LocalOp>,
    pub settings: Option<SettingsRead>,
}

impl std::fmt::Debug for LiveSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveSources")
            .field("op", &self.op.is_some())
            .field("settings", &self.settings.is_some())
            .finish()
    }
}

/// An op binding a `Debug` holder can carry (`DecisionStore`): says only whether it is bound.
#[derive(Clone, Default)]
pub struct Bound(pub Option<LocalOp>);

impl std::fmt::Debug for Bound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "bound" } else { "unbound" })
    }
}

fn unbound(name: &str, binding: &str) -> PageData {
    failed(name, "<in-process>", format!("{binding} is not bound to this console"))
}

fn failed(name: &str, what: &str, why: String) -> PageData {
    PageData::unknown(SourceReport::unknown(name, Path::new(what), true, why))
}

fn ok(name: &str, what: &str, facts: Map<String, Value>) -> PageData {
    PageData::ready(vec![SourceReport::ready(name, Path::new(what), true, 0)], facts)
}

fn json_map(v: Value) -> Map<String, Value> {
    match v { Value::Object(m) => m, _ => Map::new() }
}

fn check_exit(exit: i64, stderr: &str) -> Result<(), String> {
    if exit == 0 { return Ok(()); }
    let first = stderr.trim().lines().next().unwrap_or_default();
    Err(if first.is_empty() { format!("exit {exit}") } else { first.to_owned() })
}

fn str_at<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn nonempty_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

pub struct Verb {
    pub stdout: String,
    pub stderr: String,
    pub exit: i64,
}

pub fn task_verb(op: &LocalOp, name: &str, args: &[&str]) -> Result<Verb, String> {
    let got = op(name, json_map(json!({"args": args})))?;
    Ok(Verb {
        stdout: str_at(&got, "stdout").unwrap_or_default().to_owned(),
        stderr: str_at(&got, "stderr").unwrap_or_default().to_owned(),
        exit: got.get("exit").and_then(Value::as_i64).unwrap_or(0),
    })
}

pub fn verb_json(verb: &Verb) -> Result<Value, String> {
    check_exit(verb.exit, &verb.stderr)?;
    serde_json::from_str(&verb.stdout).map_err(|e| format!("the answer is no JSON: {e}"))
}

fn priority_rank(row: &Value) -> u32 {
    str_at(row, "priority").and_then(|p| p.strip_prefix('P')).and_then(|n| n.parse().ok()).unwrap_or(9)
}

use fleetd_infra::time::now_epoch as now_s;

pub(crate) fn tasks(op: &LocalOp) -> Result<(Vec<Value>, Vec<String>), String> {
    let verb = task_verb(op, "task.list", &["--json", "--all-projects"])?;
    check_exit(verb.exit, &verb.stderr)?;
    let listed: Vec<Value> = serde_json::from_str(if verb.stdout.trim().is_empty() { "[]" } else { &verb.stdout })
        .map_err(|e| format!("fab task list --json is no JSON list: {e}"))?;
    let rows = listed.iter().map(crate::home_work::work_row).collect();
    let notes = verb.stderr.lines().filter_map(|l| l.strip_prefix("fab task: ")).map(str::to_owned).collect();
    Ok((rows, notes))
}

pub fn work(sources: &LiveSources, settings: &ConsoleSettings, query: &Map<String, Value>) -> PageData {
    let Some(op) = sources.op.as_ref() else { return unbound("task ledger", "duty 8's task.list") };
    let (rows, notes) = match tasks(op) {
        Ok(got) => got,
        Err(why) => return failed("task ledger", "fab task list --json --all-projects", why),
    };
    let q_raw = query.get("q").and_then(Value::as_str).unwrap_or_default();
    let needle = q_raw.to_lowercase();
    let wanted = query.get("label").and_then(Value::as_str).unwrap_or_default();
    let lineage_on = query.get("lineage").and_then(Value::as_str) == Some("1");
    let matches = |row: &Value| {
        (wanted.is_empty() || row.get("labels").and_then(Value::as_array).is_some_and(|l| l.iter().any(|x| x.as_str() == Some(wanted))))
            && (needle.is_empty()
                || str_at(row, "title").unwrap_or_default().to_lowercase().contains(&needle)
                || row.get("id").is_some_and(|v| v.to_string().to_lowercase().contains(&needle)))
    };
    let (mut current, mut exceptions, mut lineage) = (Vec::new(), Vec::new(), Vec::new());
    let own = crate::home_work::own_projects_only(&rows);
    for row in rows.iter().filter(|r| matches(r)) {
        if !own && !crate::home_work::current_ledger(row) { lineage.push(row); }
        else if str_at(row, "priority") == Some("P3") { exceptions.push(row); }
        else { current.push(row); }
    }
    let cap = settings.work_rows_shown;
    let shown = if lineage_on { &lineage } else { &current };
    let at = |r: &Value| r.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0);
    let stages: Vec<Value> = crate::home_work::STAGES.iter().map(|&(key, label)| {
        let mut members: Vec<&Value> = shown.iter().copied().filter(|r| str_at(r, "stage") == Some(key)).collect();
        members.sort_by(|a, b| priority_rank(a).cmp(&priority_rank(b)).then_with(|| at(b).total_cmp(&at(a))));
        json!({"key": key, "label": label, "count": members.len(), "rows": members.into_iter().take(cap).collect::<Vec<_>>()})
    }).collect();
    let facts = json_map(json!({
        "total": rows.len(), "matched": current.len(), "gate": crate::home_work::gate_open(&rows, settings),
        "gate_projects": settings.ledger_projects,
        "gate_why": Value::Null,
        "lineage_on": lineage_on, "q": q_raw, "label": wanted, "lineage_n": lineage.len(),
        "exceptions": exceptions.iter().take(cap).collect::<Vec<_>>(), "exception_n": exceptions.len(),
        "stages": stages, "rows": &rows, "notes": notes, "read_at": now_s(),
        "dead_parts": dead_parts_facts(op),
    }));
    ok("task ledger", "fab task list --json --all-projects", facts)
}

/// The dead parts the reach check names: the count and its largest five (checks/deadparts.go). Read through the same
/// duty 8 op the task ledger rides; an unbound or refused answer reads UNKNOWN, never a zero.
fn dead_parts_facts(op: &LocalOp) -> Value {
    let words = ["q", "dead-parts", "--json"];
    let got = match op(fleetd_infra::duty::WORDS_OP, json_map(json!({"words": words}))) {
        Ok(got) => got,
        Err(why) => return json!({"state": "unknown", "why": why}),
    };
    let rc = got.get("rc").and_then(Value::as_i64).unwrap_or(0);
    if rc != 0 {
        return json!({"state": "unknown", "why": "the dead parts answer refused"});
    }
    let text = got.get("lines").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")).unwrap_or_default();
    let doc = match serde_json::from_str::<Value>(&text) { Ok(doc) => doc, Err(_) => return json!({"state": "unknown", "why": "the dead parts answer is no JSON"}) };
    if let Some(why) = doc.get("none").and_then(Value::as_str) {
        return json!({"state": "none", "why": why});
    }
    let count = doc.get("count").and_then(Value::as_u64).unwrap_or(0);
    let largest = doc.get("largest").and_then(Value::as_array).cloned().unwrap_or_default();
    let head = doc.get("head").and_then(Value::as_str);
    let lines = doc.get("lines").and_then(Value::as_u64);
    json!({"state": "ok", "count": count, "lines": lines, "head": head, "largest": largest.iter().take(5).collect::<Vec<_>>()})
}

/// The fire log's rows with each check line (`kind: check`, fleetd-hooks settle/firelog.rs) folded onto the one
/// turn that armed it, as that turn's `checked`, `matched` and `not_matched` notes; and how many checks found no
/// turn here (theirs is older than the rows). A turn number repeats in every session, so a check names its session.
/// A line written before it did goes to the latest earlier turn of that number that fired the note.
pub(crate) fn join_checks(rows: Vec<Value>) -> (Vec<Value>, u64) {
    let (checks, mut turns): (Vec<Value>, Vec<Value>) = rows.into_iter().partition(|r| str_at(r, "kind") == Some("check"));
    let mut by_turn: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    let key = |r: &Value| {
        let turn = match r.get("turn") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        (str_at(r, "seat").unwrap_or_default().to_owned(), turn)
    };
    let at = |r: &Value| r.get("t").and_then(Value::as_f64).unwrap_or(f64::NEG_INFINITY);
    for (i, turn) in turns.iter().enumerate() { by_turn.entry(key(turn)).or_default().push(i); }
    let mut unplaced = 0;
    for check in &checks {
        let Some(note) = str_at(check, "note").filter(|n| !n.is_empty()) else { continue };
        let session = str_at(check, "session");
        let armed = by_turn.get(&key(check)).into_iter().flatten().copied().filter(|&i| {
            let turn = &turns[i];
            at(turn) <= at(check)
                && (session.is_none() || str_at(turn, "session") == session)
                && turn.get("fired").and_then(Value::as_array).is_none_or(|f| f.iter().any(|n| n.as_str() == Some(note)))
        }).max_by(|&a, &b| at(&turns[a]).total_cmp(&at(&turns[b])));
        let Some(turn) = armed.and_then(|i| turns[i].as_object_mut()) else { unplaced += 1; continue };
        let verdict = match str_at(check, "verdict") {
            Some("matched") => Some("matched"),
            Some("not matched" | "not_matched") => Some("not_matched"),
            _ => None,
        };
        for k in std::iter::once("checked").chain(verdict) {
            if let Value::Array(notes) = turn.entry(k.to_owned()).or_insert_with(|| json!([])) { notes.push(json!(note)); }
        }
    }
    (turns, unplaced)
}

pub fn whispers(sources: &LiveSources, settings: &ConsoleSettings, query: &Map<String, Value>) -> PageData {
    let Some(op) = sources.op.as_ref() else { return unbound("whisper fire log", "duty 11's fleet store whispers") };
    let hours = query.get("hours").and_then(Value::as_str).and_then(|h| h.parse::<u64>().ok())
        .map_or(settings.whispers_window_h, |h| h.clamp(1, 720));
    let seat = nonempty_str(query, "seat");
    let mut args = vec!["whispers".to_owned(), "--hours".into(), hours.to_string()];
    if let Some(seat) = seat { args.extend(["--seat".into(), seat.to_owned()]); }
    args.push("--json".into());
    let what = format!("fleet store {}", args.join(" "));
    let got = match op("store.command", json_map(json!({"args": args, "cwd": "", "stdin": "", "whole": true}))) {
        Ok(got) => got,
        Err(why) => return failed("whisper fire log", &what, why),
    };
    let verb = Verb {
        stdout: str_at(&got, "stdout").unwrap_or_default().to_owned(),
        stderr: str_at(&got, "stderr").unwrap_or_default().to_owned(),
        exit: got.get("rc").and_then(Value::as_i64).unwrap_or(0),
    };
    let by_seat = match verb_json(&verb) {
        Ok(v) => v,
        Err(why) => return failed("whisper fire log", &what, why),
    };
    let Some(seat_map) = by_seat.as_object() else {
        return failed("whisper fire log", &what, "the answer is no seat map".into());
    };
    let rows = seat_map.iter().flat_map(|(key, rows)| rows.as_array().into_iter().flatten().filter_map(Value::as_object).map(move |row| {
        let mut row = row.clone();
        let seat = nonempty_str(&row, "seat").unwrap_or(key).to_owned();
        row.insert("seat".into(), Value::String(seat));
        Value::Object(row)
    })).collect();
    let (rows, unplaced) = join_checks(rows);
    ok("whisper fire log", &what, json_map(json!({"hours": hours, "seat": seat, "rows": rows, "checks_unplaced": unplaced, "turns_shown": settings.whispers_turns_shown})))
}

pub const CAPACITY_WORDS: [&str; 4] = ["capacity", "board", "--json", "--all"];

fn capacity_board_doc(op: &LocalOp) -> Result<Value, String> {
    let got = op(fleetd_infra::duty::WORDS_OP, json_map(json!({"words": CAPACITY_WORDS})))?;
    let text = |k: &str| got.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")).unwrap_or_default();
    let (out, notes) = (text("lines"), text("notes"));
    let rc = got.get("rc").and_then(Value::as_i64).unwrap_or(0);
    let parsed = serde_json::from_str::<Value>(&out).map_err(|e| format!("the answer is no JSON: {e}"));
    // A --json refusal answers its reason as `{ok: false, error, detail}` on stdout (capverbs::refuse), else on stderr.
    let refused = parsed.as_ref().ok().filter(|d| d["ok"] == false).map(|d| str_at(d, "detail").or_else(|| str_at(d, "error")).unwrap_or("refused").to_owned());
    let said = match refused { Some(why) => Err(why), None => check_exit(rc, if notes.trim().is_empty() { &out } else { &notes }) };
    said.and(parsed)
}

pub(crate) fn is_inactive_seat(live: Option<&str>) -> bool {
    live.is_some_and(|w| w.eq_ignore_ascii_case("retired") || w.eq_ignore_ascii_case("archived") || w.eq_ignore_ascii_case("gone"))
}

/// Net free lanes across living seats, never overcounting a shared pool.
///
/// Grouping living seats by `effective_cap_evidence.pool_id`: when `modes` (or `mode.by_pool`) gives `lanes` for that
/// pool, cap the pool's free headroom at `(lanes - used).max(0)` bounded above by `sum(available)`; without a `modes`
/// entry, offset `sum(available)` by `sum(overcommitted)`. Unpooled seats contribute their own `available.max(0)`.
pub(crate) fn board_free_lanes(doc: &Value) -> (Option<u64>, usize, usize) {
    let mut mode_pools: BTreeMap<String, (i64, Option<i64>)> = BTreeMap::new();
    for m in doc.get("modes").and_then(Value::as_array).into_iter().flatten() {
        if let (Some(pool), Some(lanes)) = (str_at(m, "pool").filter(|p| !p.is_empty()), m.get("lanes").and_then(Value::as_i64)) {
            mode_pools.insert(pool.to_owned(), (lanes, m.get("used").and_then(Value::as_i64)));
        }
        for (pool, sub) in m.get("by_pool").and_then(Value::as_object).into_iter().flatten() {
            if !pool.is_empty() {
                if let Some(lanes) = sub.get("lanes").and_then(Value::as_i64) {
                    mode_pools.entry(pool.clone()).or_insert((lanes, sub.get("used").and_then(Value::as_i64)));
                }
            }
        }
    }
    let mut by_pool: BTreeMap<String, (i64, i64, i64, bool)> = BTreeMap::new();
    let (mut unpooled_free, mut seats_total, mut seats_read) = (0i64, 0usize, 0usize);
    for p in doc.get("projects").and_then(Value::as_object).into_iter().flat_map(|m| m.values()) {
        for s in p.get("seats").and_then(Value::as_array).into_iter().flatten() {
            if is_inactive_seat(str_at(s, "live")) { continue; }
            seats_total += 1;
            let pool_id = s.pointer("/effective_cap_evidence/pool_id").and_then(Value::as_str).filter(|p| !p.is_empty());
            let run = s.get("running").and_then(Value::as_i64).unwrap_or(0).max(0);
            let avail = s.get("available").and_then(Value::as_i64);
            if let Some(pid) = pool_id {
                let entry = by_pool.entry(pid.to_owned()).or_default();
                entry.2 += run;
                if let Some(a) = avail {
                    seats_read += 1;
                    entry.0 += a.max(0);
                    let over = s.get("overcommitted").and_then(Value::as_i64)
                        .or_else(|| Some((s.get("running").and_then(Value::as_i64)? - s.get("effective_cap").and_then(Value::as_i64)?).max(0)))
                        .unwrap_or(0).max(0);
                    entry.1 += over;
                    entry.3 = true;
                }
            } else if let Some(a) = avail {
                seats_read += 1;
                unpooled_free += a.max(0);
            }
        }
    }
    if seats_read == 0 { return (None, 0, seats_total); }
    let mut total = unpooled_free;
    for (pid, (sum_avail, sum_over, sum_run, any_read)) in by_pool {
        if !any_read { continue; }
        total += match mode_pools.get(&pid) {
            Some(&(lanes, used_opt)) => sum_avail.min((lanes - used_opt.unwrap_or(sum_run)).max(0)),
            None => (sum_avail - sum_over).max(0),
        };
    }
    (Some(total.max(0) as u64), seats_read, seats_total)
}

fn summarize_board_lanes(doc: &Value) -> Value {
    let mut seats = 0u64;
    let mut free_seats = 0u64;
    let mut seats_unknown = 0u64;
    let mut families_free = std::collections::BTreeSet::new();
    for p in doc.get("projects").and_then(Value::as_object).into_iter().flat_map(|m| m.values()) {
        for s in p.get("seats").and_then(Value::as_array).into_iter().flatten() {
            if is_inactive_seat(str_at(s, "live")) {
                continue;
            }
            seats += 1;
            match s.get("available").and_then(Value::as_i64) {
                Some(avail) => {
                    if avail > 0 {
                        free_seats += 1;
                        if let Some(fam) = str_at(s, "family").filter(|f| !f.is_empty()) {
                            families_free.insert(fam.to_owned());
                        }
                    }
                }
                None => seats_unknown += 1,
            }
        }
    }
    let (free_lanes, seats_read, _) = board_free_lanes(doc);
    json!({
        "seats_read": seats_read,
        "state": "ok",
        "seats": seats,
        "free_seats": free_seats,
        "free_lanes": free_lanes.unwrap_or(0),
        "seats_unknown": seats_unknown,
        "families_free": families_free.into_iter().collect::<Vec<_>>(),
        "basis": "fleet capacity board",
    })
}

/// The Capacity page before its board: what the accounts hold, from the reader `/quota?format=json` answers with.
pub(crate) fn capacity_supply(quota: PageData) -> PageData {
    let mut facts = Map::new();
    let why = quota.sources.first().and_then(|s| s.why.clone()).unwrap_or_else(|| "the accounts did not read".into());
    let doc = quota.facts.get("document").cloned();
    facts.insert("supply".into(), doc.unwrap_or_else(|| json!({"state": "unread", "why": why})));
    PageData::ready(quota.sources, facts)
}

const FREE_BESIDE_TAIL_CAP: usize = 4 << 20;
const FREE_BESIDE_CACHE_MAX_PATHS: usize = 8;

#[derive(Clone, Copy)]
struct FreeBesideMinute {
    at: f64,
    /// `Some(true)` = a project had a free place beside its own waiting rows; `Some(false)` = not; `None` = waiting unread.
    free_beside: Option<bool>,
}

struct FreeBesideCacheEntry {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_s: i64,
    mtime_ns: i64,
    /// File byte offset right after the last newline already folded into `rows`.
    parsed_end: u64,
    rows: Vec<FreeBesideMinute>,
    /// Trailing partial/unterminated line bytes (if any) parsed for the current draw without advancing `parsed_end`.
    tail_row: Option<FreeBesideMinute>,
    touched: Instant,
}

#[derive(Deserialize)]
struct FreeBesideRow {
    #[serde(default)]
    at: Option<f64>,
    #[serde(default)]
    seats: Option<Value>,
    #[serde(default)]
    waiting: Option<Value>,
}

fn parse_free_beside_line(line: &[u8]) -> Option<FreeBesideMinute> {
    if line.is_empty() {
        return None;
    }
    let row: FreeBesideRow = serde_json::from_slice(line).ok()?;
    let at = row.at.filter(|v| v.is_finite())?;
    let mut free_per_project: BTreeMap<&str, i64> = BTreeMap::new();
    for s in row.seats.as_ref().and_then(Value::as_array).into_iter().flatten() {
        if s[3].as_i64().is_some_and(|run| run < s[4].as_i64().unwrap_or(i64::MAX)) {
            if let Some(name) = s.get(1).and_then(Value::as_str) {
                *free_per_project.entry(name).or_insert(0) += 1;
            }
        }
    }
    let free_beside = row.waiting.as_ref().and_then(Value::as_object).map(|m| {
        free_per_project
            .keys()
            .any(|name| m.get(*name).and_then(Value::as_i64).unwrap_or(0) > 0)
    });
    Some(FreeBesideMinute { at, free_beside })
}

fn free_beside_cache() -> &'static Mutex<HashMap<PathBuf, FreeBesideCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, FreeBesideCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn parse_complete_and_tail(bytes: &[u8], skip_first_partial: bool) -> (Vec<FreeBesideMinute>, usize, Option<FreeBesideMinute>) {
    let first = if skip_first_partial {
        bytes.iter().position(|b| *b == b'\n').map_or(bytes.len(), |i| i + 1)
    } else {
        0
    };
    let last_nl = bytes[first..].iter().rposition(|b| *b == b'\n').map(|i| first + i + 1);
    let complete_end = last_nl.unwrap_or(first);
    let mut out = Vec::new();
    for line in bytes[first..complete_end].split(|b| *b == b'\n') {
        if let Some(m) = parse_free_beside_line(line) {
            out.push(m);
        }
    }
    let tail_row = if complete_end < bytes.len() {
        parse_free_beside_line(&bytes[complete_end..])
    } else {
        None
    };
    (out, complete_end, tail_row)
}

fn read_free_beside_minutes(ledger: &Path, now: f64) -> std::io::Result<Vec<FreeBesideMinute>> {
    let meta = match std::fs::symlink_metadata(ledger) {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            if let Ok(mut map) = free_beside_cache().lock() {
                map.remove(ledger);
            }
            return Err(std::io::Error::other("not a regular file"));
        }
        Err(e) => {
            if let Ok(mut map) = free_beside_cache().lock() {
                map.remove(ledger);
            }
            return Err(e);
        }
    };
    let (dev, ino, len, mtime_s, mtime_ns) = (meta.dev(), meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec());
    let key = ledger.to_path_buf();

    // 1. Fast path: unchanged file stat -> 0 bytes read, 0 JSON parsed.
    let delta_from = {
        let mut map = free_beside_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = map.get_mut(&key) {
            if entry.dev == dev && entry.ino == ino && entry.len == len && entry.mtime_s == mtime_s && entry.mtime_ns == mtime_ns {
                entry.touched = Instant::now();
                let mut rows = entry.rows.clone();
                if let Some(t) = entry.tail_row {
                    rows.push(t);
                }
                return Ok(rows);
            }
            if entry.dev == dev && entry.ino == ino && len > entry.parsed_end && (len - entry.parsed_end) <= FREE_BESIDE_TAIL_CAP as u64 {
                Some(entry.parsed_end)
            } else {
                None
            }
        } else {
            None
        }
    };

    // 2. Open with O_NOFOLLOW outside the cache lock so disk I/O never blocks other draws.
    let mut file = fleetd_infra::fs::open_no_follow(ledger, std::fs::OpenOptions::new().read(true), false)?;
    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let (fdev, fino, flen, fmtime_s, fmtime_ns) = (fmeta.dev(), fmeta.ino(), fmeta.len(), fmeta.mtime(), fmeta.mtime_nsec());

    if let Some(offset) = delta_from.filter(|&off| fdev == dev && fino == ino && flen >= off && (flen - off) <= FREE_BESIDE_TAIL_CAP as u64) {
        file.seek(SeekFrom::Start(offset))?;
        let mut delta = Vec::with_capacity((flen - offset) as usize);
        Read::by_ref(&mut file).take(flen - offset).read_to_end(&mut delta)?;
        let (new_rows, complete_end, tail_row) = parse_complete_and_tail(&delta, false);
        let mut map = free_beside_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = map.get_mut(&key) {
            if entry.dev == fdev && entry.ino == fino && entry.parsed_end == offset {
                entry.rows.extend(new_rows);
                let keep_from = now - 15.0 * 3600.0;
                entry.rows.retain(|m| m.at >= keep_from);
                entry.len = flen;
                entry.mtime_s = fmtime_s;
                entry.mtime_ns = fmtime_ns;
                entry.parsed_end = offset + complete_end as u64;
                entry.tail_row = tail_row;
                entry.touched = Instant::now();
                let mut rows = entry.rows.clone();
                if let Some(t) = entry.tail_row {
                    rows.push(t);
                }
                return Ok(rows);
            }
        }
    }

    // 3. Cold miss or rotation/rewrite: read bounded 4 MiB tail once and populate cache.
    let start = flen.saturating_sub(FREE_BESIDE_TAIL_CAP as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((flen - start) as usize);
    Read::by_ref(&mut file).take(flen - start).read_to_end(&mut bytes)?;
    let (rows, complete_end, tail_row) = parse_complete_and_tail(&bytes, start > 0);
    let mut out = rows.clone();
    if let Some(t) = tail_row {
        out.push(t);
    }
    let mut map = free_beside_cache().lock().unwrap_or_else(|p| p.into_inner());
    if map.len() >= FREE_BESIDE_CACHE_MAX_PATHS && !map.contains_key(&key) {
        if let Some(oldest) = map.iter().min_by_key(|(_, e)| e.touched).map(|(k, _)| k.clone()) {
            map.remove(&oldest);
        }
    }
    map.insert(key, FreeBesideCacheEntry {
        dev: fdev,
        ino: fino,
        len: flen,
        mtime_s: fmtime_s,
        mtime_ns: fmtime_ns,
        parsed_end: start + complete_end as u64,
        rows,
        tail_row,
        touched: Instant::now(),
    });
    Ok(out)
}

pub fn free_beside_facts(global_dir: &Path, settings: &ConsoleSettings) -> Value {
    let zone = crate::render::display_zone(settings);
    let ledger = global_dir.join(".state").join(fleetd_bones::lanecap_sample::LEDGER);
    let now = fleetd_infra::time::now_epoch();
    let Ok(minutes) = read_free_beside_minutes(&ledger, now) else {
        return json!({"hours": [], "why": "the lane-capacity ledger did not read"});
    };
    let from = now - 12.0 * 3600.0;
    let mut out: Vec<fleetd_bones::lanecap_sample::Hour> = Vec::new();
    for m in minutes {
        if !(from..now).contains(&m.at) {
            continue;
        }
        let at_i = m.at as i64;
        let at = zone.wall_to_utc((at_i + zone.offset_at(at_i)).div_euclid(3600) * 3600) as f64;
        let idx = out.iter().position(|h| h.at == at).unwrap_or_else(|| {
            out.push(fleetd_bones::lanecap_sample::Hour { at, ..Default::default() });
            out.len() - 1
        });
        let hour = &mut out[idx];
        hour.minutes += 1;
        if hour.when.is_empty() {
            hour.when = zone.clock_12h(at as i64);
        }
        match m.free_beside {
            Some(true) => hour.count += 1,
            Some(false) => {}
            None => {
                hour.unknown += 1;
                if hour.why.is_empty() {
                    hour.why = "the waiting rows did not read on these minutes".into();
                }
            }
        }
    }
    out.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
    let hours: Vec<Value> = out
        .iter()
        .map(|h| json!({"at": h.at, "when": h.when, "count": h.count, "minutes": h.minutes, "unknown": h.unknown}))
        .collect();
    let why = hours.iter().find_map(|h| h["unknown"].as_u64().filter(|n| *n > 0).map(|_| "some minutes did not read".to_owned()));
    json!({"hours": hours, "why": why})
}

pub fn capacity(mut base: PageData, sources: &LiveSources, cache: &BoardCache, ttl_s: f64, global_dir: &Path, settings: &ConsoleSettings) -> PageData {
    const NAME: &str = "capacity board";
    let what = format!("fleet {}", CAPACITY_WORDS.join(" "));
    let read = match sources.op.as_ref() {
        Some(op) => cache.get_or_refresh(op, ttl_s),
        None => Err("duty 10's fleet capacity board is not bound to this console".to_owned()),
    };
    if let Some(pools) = base.facts.get_mut("supply").and_then(|s| s.get_mut("pools")).and_then(Value::as_array_mut) {
        replace_weekly(pools, read.as_ref().map_err(String::as_str));
    }
    // No accounts file and no pool is an install that has read no account yet; anything else is a reading to show.
    let supply = &base.facts["supply"];
    let accounts_read = supply["pools"].as_array().is_some_and(|p| !p.is_empty()) || (supply["state"] != "unread" && supply["accounts"]["state"] != "missing");
    let projects = read.as_ref().map_err(Clone::clone)
        .and_then(|r| r.doc.get("projects").and_then(Value::as_object).ok_or_else(|| "the board answered no projects".to_owned()));
    match projects {
        Ok(projects) => {
            let records: Vec<Value> = projects.iter()
                .flat_map(|(project, p)| p.get("seats").and_then(Value::as_array).into_iter().flatten().map(move |r| (project, r)))
                .filter(|(_, r)| !str_at(r, "live").is_some_and(|w| w.eq_ignore_ascii_case("retired")))
                .map(|(project, r)| json!({
                    "seat": r["seat"], "project": str_at(r, "project").unwrap_or(project.as_str()), "family": r["registered_family"],
                    "state": r["live"], "state_why": r["live_why"],
                    "running": r["running"], "running_why": r["running_why"],
                    "cap": r["cap"], "cap_source": r["cap_source"], "cap_why": r["cap_why"],
                    "room": r["available"], "room_why": r["effective_why"], "memo_age_s": r["memo_age_s"],
                    "overcommitted": r["overcommitted"],
                    "pool_id": r.pointer("/effective_cap_evidence/pool_id").cloned().unwrap_or(Value::Null),
                }))
                .collect();
            let free_lanes = read.as_ref().ok().and_then(|r| board_free_lanes(&r.doc).0);
            base.facts.extend([
                ("count".to_owned(), json!(records.len())), ("records".to_owned(), Value::Array(records)),
                ("free_lanes".to_owned(), free_lanes.map_or(Value::Null, |n| json!(n))),
                ("read_at".to_owned(), read.as_ref().map_or(Value::Null, |r| r.doc["at"].clone())),
            ]);
            base.sources.push(SourceReport::ready(NAME, Path::new(&what), true, 0));
        }
        Err(why) if !accounts_read => return failed(NAME, &what, why),
        Err(why) => {
            base.facts.insert("board_why".into(), json!(why));
            base.sources.push(SourceReport::unknown(NAME, Path::new(&what), true, why));
        }
    }
    base.facts.insert("free_beside".into(), free_beside_facts(global_dir, settings));
    // Half a page is a page: each half that did not read says so in its own place.
    base.state = "ok".into();
    base
}

pub const TRACE_VERB: [&str; 2] = ["q", "trace"];

pub fn trace_facts(mut doc: Value, since: &str, until: &str) -> Map<String, Value> {
    let events = match doc.get_mut("traceEvents").map(Value::take) { Some(Value::Array(events)) => events, _ => Vec::new() };
    let mut names: BTreeMap<(i64, i64), String> = BTreeMap::new();
    for e in &events {
        if e.get("ph").and_then(Value::as_str) != Some("M") { continue; }
        let (Some(pid), Some(tid)) = (e.get("pid").and_then(Value::as_i64), e.get("tid").and_then(Value::as_i64)) else { continue };
        if let Some(name) = e.get("args").and_then(|a| a.get("name")).and_then(Value::as_str) {
            names.insert((pid, tid), name.to_owned());
        }
    }
    let rows: Vec<Value> = events.into_iter().filter(|e| e.get("ph").and_then(Value::as_str) != Some("M")).map(|e| {
        let mut row = if let Value::Object(row) = e { row } else { Map::new() };
        let pid = row.get("pid").and_then(Value::as_i64).unwrap_or(0);
        let tid = row.get("tid").and_then(Value::as_i64).unwrap_or(0);
        let seat = names.get(&(pid, 0)).or_else(|| names.get(&(pid, tid))).cloned().unwrap_or_default();
        let track = names.get(&(pid, tid)).cloned().unwrap_or_default();
        row.insert("seat".into(), Value::String(seat));
        row.insert("track".into(), Value::String(track));
        Value::Object(row)
    }).collect();
    let other = doc.get_mut("otherData").map_or(Value::Null, Value::take);
    let total: u64 = other.get("events").and_then(Value::as_object).map(|c| c.values().filter_map(Value::as_u64).sum()).unwrap_or(0);
    json_map(json!({
        "rows": rows, "events_total": total,
        "events_by_kind": other.get("events").cloned().unwrap_or_else(|| json!({})),
        "edges": other.get("edges").cloned().unwrap_or_else(|| json!({})),
        "notes": other.get("notes").cloned().unwrap_or_else(|| json!([])),
        "from": other.get("from").cloned().unwrap_or(Value::Null),
        "until_ts": other.get("until").cloned().unwrap_or(Value::Null),
        "since": since, "until": until, "read_at": now_s(),
    }))
}

/// The Trace page: `fleet q trace --since S [--until T] --seat S --json` through the front's router (duty 5's
/// projection), never a trace file of the console's own. Unbound, or refused, it is UNKNOWN with the reason.
pub fn trace(sources: &LiveSources, query: &Map<String, Value>) -> PageData {
    const NAME: &str = "trace";
    let Some(op) = sources.op.as_ref() else { return unbound(NAME, "duty 5's fleet q trace") };
    let since = query.get("since").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("1h");
    let until = query.get("until").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
    let seat = query.get("seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
    let mut words: Vec<&str> = TRACE_VERB.to_vec();
    words.extend(["--since", since]);
    if !until.is_empty() { words.extend(["--until", until]); }
    if !seat.is_empty() { words.extend(["--seat", seat]); }
    words.push("--json");
    let what = format!("fleet {}", words.join(" "));
    let reply = match op(fleetd_infra::duty::WORDS_OP, json_map(json!({"words": words}))) {
        Ok(reply) => reply,
        Err(why) => return failed(NAME, &what, why),
    };
    if reply.get("rc").and_then(Value::as_i64) != Some(0) {
        let said = reply.get("notes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).find(|s| !s.trim().is_empty())
            .or_else(|| reply.get("lines").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).find(|s| !s.trim().is_empty()))
            .unwrap_or("the trace command answered no reason");
        return failed(NAME, &what, said.trim().to_owned());
    }
    let text = reply.get("lines").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).find(|s| !s.trim().is_empty()).unwrap_or("");
    let doc = match serde_json::from_str::<Value>(text) {
        Ok(doc) => doc,
        Err(e) => return failed(NAME, &what, format!("the answer is no JSON: {e}")),
    };
    ok(NAME, &what, trace_facts(doc, since, until))
}

pub fn settings_page(sources: &LiveSources, settings: &ConsoleSettings, query: &Map<String, Value>) -> PageData {
    let Some(read) = sources.settings.as_ref() else { return unbound("settings product", "duty 11's settings product") };
    let product = if query.get("product").and_then(Value::as_str) == Some("fab") { "fab" } else { "fleet" };
    let q = query.get("q").and_then(Value::as_str).unwrap_or_default();
    match read(product, q, settings.settings_rows_shown) {
        Ok(Value::Object(facts)) => ok("settings product", product, facts),
        Ok(_) => failed("settings product", product, "the product answered no object".into()),
        Err(why) => failed("settings product", product, why),
    }
}

fn adapt_transport(raw: Value) -> Result<(Value, Option<u64>), String> {
    let Value::Object(mut obj) = raw else {
        return Err("chat.transport answered no object".into());
    };
    let total_rows = obj.get("total_rows").and_then(Value::as_u64);
    if obj.get("lines").and_then(Value::as_array).is_some() {
        if let Some(why) = nonempty_str(&obj, "refused") {
            return Err(why.to_owned());
        }
        return Ok((Value::Object(obj), total_rows));
    }
    let (Some(rooms), Some(rows)) = (obj.get("rooms").and_then(Value::as_u64), total_rows) else {
        return Err("chat.transport answered an unrecognized payload".into());
    };
    let provider = nonempty_str(&obj, "provider").unwrap_or("chat transport");
    let availability = nonempty_str(&obj, "availability").unwrap_or("observed");
    let room_word = if rooms == 1 { "room" } else { "rooms" };
    let row_word = if rows == 1 { "row" } else { "rows" };
    let summary = format!("{provider} ({availability}): {rows} {row_word} across {rooms} {room_word}");
    let mut notes = Vec::new();
    if let Some(window_s) = obj.get("window_s").and_then(Value::as_u64) {
        notes.push(Value::String(format!("census window: {window_s}s")));
    }
    if let Some(why) = nonempty_str(&obj, "watch_why") {
        notes.push(Value::String(format!("room watch fallback (polling): {why}")));
    }
    obj.insert("lines".into(), json!([summary]));
    obj.insert("notes".into(), Value::Array(notes));
    Ok((Value::Object(obj), Some(rows)))
}

/// Merge live `identity.stats` (duty 2) and `chat.transport` (duty 9) reads onto the file-backed Signing page.
/// Leaves `base` untouched when no `LocalOp` is bound (standalone file-backed tests).
pub fn signing(mut base: PageData, sources: &LiveSources) -> PageData {
    let Some(op) = sources.op.as_ref() else { return base; };
    let identity_ok = match op("identity.stats", Map::new()) {
        Ok(Value::Object(obj)) => {
            let ok = obj.get("refused").and_then(Value::as_str).is_none();
            let rep = if ok {
                SourceReport::ready("seat identity", Path::new("identity.stats"), true, 0)
            } else {
                let why = nonempty_str(&obj, "refused").unwrap_or("identity.stats refused").to_owned();
                SourceReport::unknown("seat identity", Path::new("identity.stats"), true, why)
            };
            base.sources.push(rep);
            base.facts.insert("identity".into(), Value::Object(obj));
            ok
        }
        Ok(_) => {
            let why = "identity.stats answered no object".to_owned();
            base.sources.push(SourceReport::unknown("seat identity", Path::new("identity.stats"), true, why.clone()));
            base.facts.insert("identity".into(), json!({"refused": why}));
            false
        }
        Err(why) => {
            base.sources.push(SourceReport::unknown("seat identity", Path::new("identity.stats"), true, why.clone()));
            base.facts.insert("identity".into(), json!({"refused": why}));
            false
        }
    };
    let transport_ok = match op("chat.transport", Map::new()).and_then(adapt_transport) {
        Ok((tr, total_rows)) => {
            base.sources.push(SourceReport::ready("chat transport", Path::new("chat.transport"), true, 0));
            base.facts.insert("transport".into(), tr);
            if let Some(rows) = total_rows {
                base.facts.insert("chat".into(), json!({"rows": rows}));
            }
            true
        }
        Err(why) => {
            base.sources.push(SourceReport::unknown("chat transport", Path::new("chat.transport"), true, why.clone()));
            base.facts.insert("transport".into(), json!({"refused": why}));
            false
        }
    };
    if base.state == "unknown" && (identity_ok || transport_ok) {
        if !base.facts.contains_key("chain") {
            let (why, path) = base.sources.first().map_or_else(
                || ("attestation chain did not read".to_owned(), String::new()),
                |s| (s.why.clone().unwrap_or_else(|| "attestation chain did not read".to_owned()), s.path.clone()),
            );
            base.facts.insert("chain".into(), json!({"state": "UNKNOWN", "why": why, "path": path}));
        }
        if !base.facts.contains_key("read_at") {
            base.facts.insert("read_at".into(), json!(now_s()));
        }
        base.state = "ok".into();
    }
    base
}

fn gemini_room(p: &Value) -> bool {
    let group = |k| str_at(p, k).is_some_and(|g| g.eq_ignore_ascii_case("gemini models"));
    (p["family"] == "antigravity" && group("quota_group")) || group("burst_of")
}

/// The pools as budgets, without a board: the rooms [`replace_weekly`] folds into one card are one budget, each other
/// pool its own.
pub(crate) fn budgets(pools: &[Value]) -> Vec<Vec<&Value>> {
    let (week, mut all): (Vec<&Value>, Vec<&Value>) = pools.iter().partition(|p| gemini_room(p));
    let mut out: Vec<Vec<&Value>> = all.drain(..).map(|p| vec![p]).collect();
    if !week.is_empty() { out.push(week); }
    out
}

/// Each seat's helper limit as the board that shares out helpers has it, put on the Agents page's records: the one limit
/// /capacity lists. A seat the board gives none keeps its record's.
pub(crate) fn with_limits(mut data: PageData, board: &Value) -> PageData {
    let limits: BTreeMap<&str, u64> = board["projects"].as_object().into_iter().flatten().flat_map(|(_, p)| p["seats"].as_array().into_iter().flatten())
        .filter_map(|r| Some((r["seat"].as_str()?, r["cap"].as_u64()?))).collect();
    for r in data.facts.get_mut("records").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(cap) = r["seat"].as_str().and_then(|s| limits.get(s)) { r["cap"] = json!(cap); }
    }
    data
}

/// Only the board decides the joint balance, burn and sustainable rate. In particular, the
/// pane's own left_pct/reset_h can describe a different window than its weekly meter.
fn weekly_card(read: &BoardRead) -> Option<Value> {
    let board = &read.doc;
    let rooms = board["pools"]["rooms"].as_array()?;
    // The board can carry two rooms for one account, the one its weekly meter reads and an older one without it: an
    // account is one row, from the room that reads.
    let mut accounts: Vec<&Value> = Vec::new();
    for r in rooms.iter().filter(|r| gemini_room(r) && r["account"].is_string()) {
        match accounts.iter_mut().find(|kept| kept["account"] == r["account"]) {
            Some(kept) if kept["weekly_meter"]["left"].is_null() => *kept = r,
            Some(_) => {}
            None => accounts.push(r),
        }
    }
    let mut draw = Vec::new();
    let mut notes = Vec::new();
    let mut unread = false;
    for r in accounts {
        let name = r["account"].as_str()?;
        let meter = &r["weekly_meter"];
        let reset = meter["reset"].as_f64().zip(board["at"].as_f64()).filter(|(t, at)| t > at).map(|(t, at)| (t - at) / 3600.0);
        if let (Some(left), Some(h)) = (meter["left"].as_f64(), reset) {
            draw.push(json!({"label":name, "left_pct":left, "pool_pct":left, "reset_h":h}));
            if let Some(note) = str_at(r, "last_good_note") { notes.push(format!("{name}: {note}")); }
        } else {
            unread = true;
            notes.push(format!("{name} unread"));
            draw.push(json!({"label":name, "why":str_at(r, "why").unwrap_or("weekly meter unread")}));
        }
    }
    let mode = board["modes"].as_array().into_iter().flatten()
        .find(|m| m["family"] == "antigravity" && m["pool"] == "gemini models weekly");
    if draw.len() < 2 && mode.is_none() && !rooms.iter().any(|r| gemini_room(r) && r["weekly_view"] == true) { return None; }
    let mut card = json!({"name":"Gemini", "family":"antigravity", "scope":"shared", "weekly":true,
        "state":"UNKNOWN", "accounts":draw.len(), "draw":draw});
    if let Some(m) = mode.filter(|m| !unread && draw.len() >= 2 && m["capacity_pct"].as_f64() == Some(100.0 * draw.len() as f64)) {
        card["state"] = m["mode"].clone();
        card["left_pct"] = m["read_pct"].clone();
        for key in ["capacity_pct", "burn_pct_h", "pace_pct_h"] { card[key] = m[key].clone(); }
        let rate = |key: &str| m[key].as_f64().map_or_else(|| "unread".into(), |v| format!("{v:.2}%/h"));
        notes.push(format!("burn {}, allowed {}", rate("burn_pct_h"), rate("pace_pct_h")));
        let seats = board["projects"].as_object().into_iter().flat_map(|ps| ps.values())
            .flat_map(|p| p["seats"].as_array().into_iter().flatten())
            .filter(|s| s["effective_cap_evidence"]["pool_id"] == m["pool"] && !is_inactive_seat(str_at(s, "live")))
            .filter_map(|s| {
                // The trainer on the board row is not the quota pool or the program that drew from it.
                let family = str_at(s, "registered_family").unwrap_or(fleetd_seats::seatwords::UNKNOWN_WORD);
                Some(format!("{} {} (family: {family})", str_at(s, "seat")?, s["effective_cap"].as_i64()?))
            }).collect::<Vec<_>>();
        if !seats.is_empty() { notes.push(format!("lane ceilings: {}", seats.join(", "))); }
    } else {
        notes.push("combined week unread".into());
    }
    if let Some(age) = read.held_age {
        card["board_age_s"] = json!(age.as_secs());
        notes.push(format!("board read {} min ago", age.as_secs() / 60));
    }
    card["says"] = json!(notes.join("; "));
    Some(card)
}

/// [`replace_weekly`] over a board document somebody already holds.
pub(crate) fn fold_week(pools: &mut Vec<Value>, board: Result<Arc<Value>, String>) {
    let read = board.map(|doc| BoardRead { doc, held_age: None });
    replace_weekly(pools, read.as_ref().map_err(String::as_str));
}

fn replace_weekly(rooms: &mut Vec<Value>, read: Result<&BoardRead, &str>) {
    let card = read.ok().and_then(weekly_card).or_else(|| {
        // A failed board read must not resurrect the two even-pace cards as decisions.
        let board_rooms = read.ok().and_then(|r| r.doc["pools"]["rooms"].as_array());
        (rooms.iter().filter(|p| gemini_room(p)).count() > 1 && board_rooms.is_none_or(Vec::is_empty))
            .then(|| json!({"name":"Gemini", "family":"antigravity", "state":"UNKNOWN", "weekly":true,
                            "says":read.err().unwrap_or("combined week unread")}))
    });
    if let Some(card) = card {
        rooms.retain(|p| !gemini_room(p));
        rooms.push(card);
    }
}

pub fn quota(mut base: PageData, sources: &LiveSources, cache: &BoardCache, ttl_s: f64) -> PageData {
    let Some(op) = sources.op.as_ref() else { return base };
    let Some(pools) = base.facts.get_mut("document").and_then(|d| d.get_mut("pools")).and_then(Value::as_array_mut) else { return base };
    let path = Path::new("fleet capacity board --json --all");
    match cache.get_or_refresh(op, ttl_s) {
        Ok(read) => {
            replace_weekly(pools, Ok(&read));
            base.sources.push(SourceReport::ready("capacity board", path, true, 0));
        }
        Err(why) => {
            replace_weekly(pools, Err(&why));
            base.sources.push(SourceReport::unknown("capacity board", path, true, why));
        }
    }
    base
}

/// Enrich `/pulse` with live free lanes and pool rooms from `fleet capacity board --json --all` when bound.
/// Uses the `Console`-scoped stale-while-revalidate `board_cache` (under `settings.seats_ttl_s`) so
/// warm `/pulse` draws never block 200+ ms on `fleet capacity board` while hub vitals stay live.
pub fn pulse(mut base: PageData, sources: &LiveSources, board_cache: &BoardCache, ttl_s: f64) -> PageData {
    let Some(op) = sources.op.as_ref() else { return base };
    if base.state != "ok" {
        return base;
    }
    let snapshot = base.facts.get_mut("rows").and_then(Value::as_array_mut)
        .and_then(|rs| rs.iter_mut().rev().find(|r| crate::pages_ops_supply::is_pulse_snapshot(r)));
    let snap = match snapshot {
        Some(s) => s,
        None => match base.facts.get_mut("document").filter(|s| crate::pages_ops_supply::is_pulse_snapshot(s)) {
            Some(s) => s,
            None => return base,
        },
    };
    let path = Path::new("fleet capacity board --json --all");
    match board_cache.get_or_refresh(op, ttl_s) {
        Ok(read) => {
            let mut lanes = summarize_board_lanes(&read.doc);
            if let Some(age) = read.held_age { lanes["board_age_s"] = json!(age.as_secs()); }
            snap["lanes"] = lanes;
            // Which budgets there are is the account record's, as /capacity lists them. The board's rooms are its meters, more
            // than those; the room of the same name only says more about its budget.
            if let Some(pools) = snap.pointer_mut("/capacity/pools/rooms").and_then(Value::as_array_mut) {
                let rooms = read.doc["pools"]["rooms"].as_array();
                for pool in pools.iter_mut() {
                    if let Some(room) = rooms.into_iter().flatten().find(|r| r["name"] == pool["name"]) { *pool = room.clone(); }
                }
                replace_weekly(pools, Ok(&read));
            }
            base.sources.push(SourceReport::ready("capacity board", path, true, 0));
        }
        Err(why) => {
            snap["lanes"] = json!({"state":"UNKNOWN", "why":why});
            if let Some(rooms) = snap.pointer_mut("/capacity/pools/rooms").and_then(Value::as_array_mut) {
                replace_weekly(rooms, Err(&why));
            }
            base.sources.push(SourceReport::unknown("capacity board", path, true, why));
        }
    }
    base
}

/// Short one-line summary for a seat's `Later` column on `/plan`; full per-seat diagnostics live on `/capacity`.
fn compact_later_why(s: &Value) -> &str {
    if str_at(s, "live").is_some_and(|w| w.eq_ignore_ascii_case("asleep")) {
        return "asleep (once woken)";
    }
    let Some(raw) = str_at(s, "effective_why").map(str::trim).filter(|w| !w.is_empty()) else {
        return "0 free lanes now";
    };
    let head = raw.split_once(": ").map_or(raw, |(h, _)| h);
    let head = head.split_once(" (").map_or(head, |(h, _)| h).trim();
    if head.is_empty() { "0 free lanes now" } else { head }
}

/// Enrich `/plan` with live free lanes and per-project `now`/`later` seats from `fleet capacity board --json --all`.
pub fn plan(mut base: PageData, sources: &LiveSources, board_cache: &BoardCache, ttl_s: f64) -> PageData {
    let Some(op) = sources.op.as_ref() else { return base };
    if base.state != "ok" {
        return base;
    }
    let read = match board_cache.get_or_refresh(op, ttl_s) {
        Ok(read) => read,
        Err(why) => {
            if let Some(root) = base.facts.get_mut("document").and_then(Value::as_object_mut) {
                if let Some(res) = root.get_mut("resources").and_then(Value::as_object_mut) {
                    res.insert("state".into(), json!("UNKNOWN"));
                    res.insert("why".into(), json!(why));
                }
            }
            base.sources.push(SourceReport::unknown("capacity board", Path::new("fleet capacity board --json --all"), true, why));
            return base;
        }
    };
    let doc = &read.doc;
    let mut lanes = summarize_board_lanes(doc);
    if let Some(age) = read.held_age {
        if let Some(m) = lanes.as_object_mut() {
            m.insert("board_age_s".into(), json!(age.as_secs()));
        }
    }
    let mut by_project: BTreeMap<String, (Vec<Value>, Vec<Value>)> = BTreeMap::new();
    for (proj, p) in doc.get("projects").and_then(Value::as_object).into_iter().flatten() {
        let entry = by_project.entry(proj.clone()).or_default();
        for s in p.get("seats").and_then(Value::as_array).into_iter().flatten() {
            if is_inactive_seat(str_at(s, "live")) {
                continue;
            }
            let Some(seat) = str_at(s, "seat").filter(|x| !x.is_empty()) else { continue };
            match s.get("available").and_then(Value::as_i64) {
                Some(avail) if avail > 0 => {
                    entry.0.push(json!({"seat": seat, "why": format!("{avail} free lane{}", if avail == 1 { "" } else { "s" }), "wake": false}));
                }
                _ => {
                    entry.1.push(json!({"seat": seat, "until": compact_later_why(s)}));
                }
            }
        }
    }
    if let Some(root) = base.facts.get_mut("document").and_then(Value::as_object_mut) {
        if let Some(res) = root.get_mut("resources").and_then(Value::as_object_mut) {
            if let Some(card) = weekly_card(&read) { res.insert("weekly".into(), card); }
            if let Some(lm) = lanes.as_object() {
                for k in ["seats", "free_seats", "free_lanes", "seats_unknown", "families_free", "basis", "board_age_s"] {
                    if let Some(v) = lm.get(k) {
                        res.insert(k.into(), v.clone());
                    }
                }
                res.insert("state".into(), json!("ok"));
            }
        }
        if let Some(items) = root.get_mut("items").and_then(Value::as_array_mut) {
            for item in items.iter_mut().filter_map(Value::as_object_mut) {
                if item.contains_key("now") && item.contains_key("later") {
                    continue;
                }
                let proj = item.get("project").and_then(Value::as_str).unwrap_or("");
                let (now_seats, later_seats) = by_project.get(proj).cloned().unwrap_or_default();
                item.entry("now".to_owned()).or_insert_with(|| Value::Array(now_seats));
                item.entry("later".to_owned()).or_insert_with(|| Value::Array(later_seats));
            }
        }
        base.sources.push(SourceReport::ready("capacity board", Path::new("fleet capacity board --json --all"), true, 0));
    }
    base
}

/// The page `key` reads live when its source is bound, else None so standalone file-backed tests keep working.
pub fn read(key: &str, sources: &LiveSources, settings: &ConsoleSettings, query: &Map<String, Value>) -> Option<PageData> {
    match key {
        "work" if sources.op.is_some() => Some(work(sources, settings, query)),
        "whispers" if sources.op.is_some() => Some(whispers(sources, settings, query)),
        "settings" if sources.settings.is_some() => Some(settings_page(sources, settings, query)),
        "trace" if sources.op.is_some() => Some(trace(sources, query)),
        _ => None,
    }
}

#[cfg(test)]
mod free_beside_cache_tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    // danger: stuck: uncached 4 MiB lane-capacity.jsonl re-parse stalls warm /capacity draws past hub bar
    #[test]
    fn free_beside_facts_caches_warm_draws_and_handles_incremental_appends_and_rotation() {
        let rchar = || {
            std::fs::read_to_string("/proc/thread-self/io").unwrap()
                .lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok()).unwrap()
        };
        let row = |at: f64, waiting: Option<Value>, free: bool| {
            let seats: Vec<Value> = (0..24)
                .map(|i| json!([format!("s{i}"), "alpha", "claude", if i == 0 && free { 0 } else { 4 }, 4, "turn 1 + 0 subagents", 4]))
                .collect();
            let mut m = Map::from_iter([
                ("at".into(), json!(at)),
                ("seats".into(), Value::Array(seats)),
                ("families".into(), json!({"pad": "x".repeat(2048)})),
            ]);
            if let Some(w) = waiting { m.insert("waiting".into(), w); }
            serde_json::to_string(&Value::Object(m)).unwrap()
        };
        let uniq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-free-beside-{}-{uniq}", std::process::id()));
        let state = dir.join(".state");
        std::fs::create_dir_all(&state).unwrap();
        let ledger = state.join(fleetd_bones::lanecap_sample::LEDGER);
        let now = fleetd_infra::time::now_epoch();
        let base_h = ((now as i64) / 3600) * 3600 - 4 * 3600;
        let (mut buf, mut parsed) = (String::new(), Vec::new());
        for i in 0..600 {
            let w = match i % 5 { 0 => None, 1 => Some(json!({"alpha": 2})), 2 => Some(json!({"beta": 3})), _ => Some(json!({})) };
            let line = row((base_h + i * 20) as f64, w, i % 2 == 0);
            parsed.push(serde_json::from_str::<Value>(&line).unwrap());
            buf.push_str(&line);
            buf.push('\n');
        }
        std::fs::write(&ledger, &buf).unwrap();
        let settings = ConsoleSettings::default();
        let cold = free_beside_facts(&dir, &settings);
        let zone = crate::render::display_zone(&settings);
        let refs: Vec<&Value> = parsed.iter().collect();
        let expected: Vec<Value> = fleetd_bones::lanecap_sample::free_beside(&refs, None, now - 12.0 * 3600.0, 12.0 * 3600.0, &zone)
            .iter().map(|h| json!({"at": h.at, "when": h.when, "count": h.count, "minutes": h.minutes, "unknown": h.unknown})).collect();
        assert_eq!(cold["hours"], Value::Array(expected));
        let r0 = rchar();
        for _ in 0..15 { assert_eq!(free_beside_facts(&dir, &settings)["hours"], cold["hours"]); }
        let warm_rchar = rchar().saturating_sub(r0);
        assert!(warm_rchar < 64_000, "15 warm reads cost {warm_rchar} B (expected < 64 KiB)");
        let mut f = std::fs::OpenOptions::new().append(true).open(&ledger).unwrap();
        writeln!(f, "{}", row(now - 30.0, Some(json!({"alpha": 1})), true)).unwrap();
        drop(f);
        let r1 = rchar();
        let after = free_beside_facts(&dir, &settings);
        assert!(rchar().saturating_sub(r1) < 64_000, "1-line append must read O(delta)");
        let sum = |v: &Value, k: &str| -> u64 { v["hours"].as_array().unwrap().iter().filter_map(|h| h[k].as_u64()).sum() };
        assert_eq!(sum(&after, "count"), sum(&cold, "count") + 1);
        let tmp = state.join("lane-capacity.tmp");
        std::fs::write(&tmp, format!("{}\n", row(now - 10.0, Some(json!({"alpha": 1})), true))).unwrap();
        std::fs::rename(&tmp, &ledger).unwrap();
        assert_eq!(sum(&free_beside_facts(&dir, &settings), "minutes"), 1);
        std::fs::remove_file(&ledger).unwrap();
        assert_eq!(free_beside_facts(&dir, &settings), json!({"hours": [], "why": "the lane-capacity ledger did not read"}));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
