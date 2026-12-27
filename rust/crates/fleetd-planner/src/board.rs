
use crate::capacity::{Inputs, Limit, PlanOverride};
use crate::modes::{self, family_word};
use crate::reading::{self, Room};
use crate::settings::Settings;
use crate::words::State;
use crate::{meters, rooms, Verb};
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The held minutes fold slot a board pass reads through, shared with the usage fold's pass.
pub(crate) type UsageSlot = Arc<std::sync::Mutex<Option<(fleetd_infra::ledger_resume::LedgerCursor, crate::usagefold::MinutesFold)>>>;
pub(crate) type GoSlot = Arc<crate::goallowance::FoldSlot>;

/// A word per seat from duty 2 over one census walk: its verdict (`fleet seat state`'s), or its program fact (running or
/// gone); Err names why a seat's did not read.
pub type AccountReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, Result<(String, String), String>> + Send + Sync>;
pub type LiveReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, Result<String, String>> + Send + Sync>;
/// The name of the computer a seat runs on, read off its own gate file (duty 2 `guest_node`), or why it did not read:
/// `Ok(None)` per seat when the seat is no guest or its gate stands or names none.
pub type NodeReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, Result<Option<String>, String>> + Send + Sync>;
/// How many helpers fleet itself runs for one seat now (duty 2 `headless_helpers_of`), or why it did not read.
pub type HelpersReader = Arc<dyn Fn(&str) -> Result<i64, String> + Send + Sync>;
pub type TaskReader = Arc<dyn Fn(&fleetd_tasks::Select<'_>) -> Result<Vec<Value>, String> + Send + Sync>;
/// Each seat's owed inbox row count from duty 9 (`None` per seat when reading its inbox hit a fault).
pub type OwedReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, Option<i64>> + Send + Sync>;
/// Each seat's beacon verdict and why (duty 9's `wake_path`): the board's `beacon` column. `None` per seat when the seat's
/// beacon did not read; the front binds it from `fleetd-chat`'s beacon registry reader.
pub type BeaconReader = Arc<dyn Fn(&[String], f64) -> BTreeMap<String, Option<(String, String)>> + Send + Sync>;

pub type MakerReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, String> + Send + Sync>;
pub type LandsReader = Arc<dyn Fn() -> Result<Vec<fleetd_tasks::brief::LandOutcome>, String> + Send + Sync>;

pub type DispatchReader = Arc<dyn Fn() -> Result<Vec<Value>, String> + Send + Sync>;

/// The other duties' readers the board reads; None is not bound (UNKNOWN on the board, said).
#[derive(Clone, Default)]
pub struct Sources {
    /// How many helpers fleet itself runs for a seat (duty 2's headless pane host), beside the seat's own subagents.
    pub helpers: Option<HelpersReader>,
    /// Each seat's verdict word (the board's live column).
    pub live: Option<LiveReader>,
    /// The name of the computer a seat whose state word says it runs on another computer runs on (duty 2's guest gate
    /// file): the board's `live_why` for such a seat. None means not bound on this front.
    pub live_node: Option<NodeReader>,
    pub tasks: Option<TaskReader>,
    pub dispatch: Option<DispatchReader>,
    /// Each seat's owed inbox row count from duty 9 (`fleetd-chat`): None means not bound on this front.
    pub owed: Option<OwedReader>,
    /// Each seat's beacon verdict and why (duty 9's `wake_path` over the beacon registry): the board's `beacon` column.
    /// None means not bound on this front (the board says BEACON_UNREAD).
    pub beacons: Option<BeaconReader>,
    pub program: Option<LiveReader>,
    /// The account each seat's running process is proven to spend, and how (duty 2's `running_accounts`): seat-facts.json's
    /// `account`. None means not bound on this front, so each reads UNKNOWN.
    pub accounts: Option<AccountReader>,
    /// Each seat's live main processes (duty 2's census): the free-slots memo writer adopts a seat no hook reached from it.
    pub rows: Option<crate::seatlive::RowsReader>,
    /// The chat store, whose roster names the project a seat's memo carries.
    pub chat_dir: Option<std::path::PathBuf>,
    /// The process census's state dir, where the memo writer files each harness process's session.
    pub sessions_dir: Option<std::path::PathBuf>,
    pub custody: Option<std::path::PathBuf>,
    /// The account switch's effects (pane host, seat register and lifecycle, panes, chat, proofs), bound by the front.
    pub autoswitch: Option<crate::autoswitch::Bound>,
    pub pull: Option<crate::planlead::Pull>,
    pub digest: Option<crate::planlead::Digest>,
    /// Lane-fill's own sample of a seat (fleetd-tasks resident/lanefill.rs `Read`): its free lanes and the rows of its own a
    /// helper could start on, so `fleet plan` names what lane-fill starts. None means not bound on this front (the picks say
    /// UNKNOWN).
    pub fill: Option<fleetd_tasks::resident::lanefill::Read>,
    /// The hub's process starts and the longest wait of a landing job, as the stack looks last read them ([`crate::hubroof`]).
    /// None means not bound on this front (the board then prints no roof line).
    pub hub_roof: Option<crate::hubroof::Reader>,
    pub makers: Option<MakerReader>,
    pub lands: Option<LandsReader>,
    pub lead_of: Option<crate::planlead::LeadOf>,
    pub carried: Option<crate::planlead::Carried>,
}

const HEAD: &str = "fleet capacity board (basic) — per project, per seat: family, role, live subagents of authorized cap, held rows, \
load verdict; not read here: launch caps, lands, dispatch rows, lane leases, walls";
pub const UNPLACED: &str = "(unplaced)";
const LOAD_WORDS: [&str; 8] = ["OVERLOADED", "NEEDS WORK", "IDLE LANES", "OK", "STALLED", "PARKED", ANSWERS, "UNKNOWN"];
/// The load of a seat at a rest for pace: no work, but it answers asks.
const ANSWERS: &str = "ANSWERS ONLY";
const HIDDEN: [&str; 7] = ["gone", "crashed", "retired", "archived", "unattended", "asleep", "saved only"];
const SEAT_COL: usize = 24;
const SOURCE_COL: usize = 34;
const SHARED: &str = "shared";
/// The ceiling of a seat the ceilings were not read for: a down or retired seat `--all` lists shares no pool's lanes.
const CEILING_GONE: &str = "the seat is down or retired: it shares no pool's lanes";

/// Why a seat the ceilings leave out has none, by its own verdict word: a seat at rest is not down or retired, and a seat
/// whose state did not read is not known to be.
fn no_ceiling(word: Option<&str>) -> String {
    match word.map(|w| w.trim().to_lowercase()).as_deref() {
        Some("asleep" | "paused") => "the seat is at rest: it takes no lanes until it is woken".into(),
        Some("saved only" | "crashed") => "the seat is down: it takes no lanes until it is woken".into(),
        Some("gone" | "retired" | "archived") => CEILING_GONE.into(),
        None | Some("" | "unknown") => "what the seat is doing did not read, so its share of the pool's lanes is not known".into(),
        Some(_) => format!("the seat reads {}: it shares no pool's lanes", fleetd_seats::state::shown(word.unwrap_or_default().trim())),
    }
}
const BEACON_UNREAD: &str = "beacon unread: the beacon verdict did not read, and the seat-reachability column owes this seat's";
const NOT_BOUND: &str = "not bound on this front";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Shape {
    pub verb: &'static str,
    pub project: Option<String>,
    pub all: bool,
}

struct FlightState {
    done: bool,
    got: Option<Result<Value, String>>,
    stage: String,
}

struct Flight {
    state: std::sync::Mutex<FlightState>,
    cv: std::sync::Condvar,
    started: f64,
}

struct LastBoard {
    completed_at: f64,
    got: Value,
}

#[derive(Default)]
struct BudgetInner {
    flights: std::sync::Mutex<std::collections::HashMap<Shape, Arc<Flight>>>,
    last: std::sync::Mutex<std::collections::HashMap<Shape, LastBoard>>,
}

#[derive(Clone, Default)]
pub struct Budget {
    inner: Arc<BudgetInner>,
}

/// What one bounded call answers.
pub enum Bounded {
    /// The worker answered within the budget: the board, or why it did not read.
    Done(Result<Value, String>),
    /// Past the budget and a board of this shape had completed: that board, and the stale note to set on it.
    Stale { got: Value, stale: Value },
    /// Past the budget and no board of this shape has completed yet: the worker is still running.
    Warming { stage: String, cause: String },
}

/// How a running compute names the stage it is in (for the stale and warming answers).
pub(crate) type Stage<'a> = &'a dyn Fn(&str);

use fleetd_infra::time::now_epoch as unix_now;

pub(crate) fn board_budget_s(s: &Settings) -> f64 {
    const BOARD_BUDGET_MAX_S: f64 = 25.0;
    match s.number("capacity.board_budget_s") {
        Some(b) if b.is_finite() && b > 0.0 => b.min(BOARD_BUDGET_MAX_S),
        _ => 8.0,
    }
}

pub(crate) fn board_fresh_s(s: &Settings) -> f64 {
    const BOARD_FRESH_MAX_S: f64 = 900.0;
    const BOARD_FRESH_DEFAULT_S: f64 = 30.0;
    match s.number("capacity.board_fresh_s") {
        Some(f) if f.is_finite() && f >= 0.0 => f.min(BOARD_FRESH_MAX_S),
        _ => BOARD_FRESH_DEFAULT_S,
    }
}

fn budget_text(budget_s: f64) -> String {
    if budget_s.fract() == 0.0 { format!("{}", budget_s as i64) } else { format!("{budget_s}") }
}

impl Budget {
    /// Run (or join) the shape's one worker and wait at most `budget_s` seconds for it. A board this shape
    /// completed within `fresh_s` seconds answers the call as it stands, worker running or none: the held doc
    /// carries its own `at`, so its age is never hidden, and its inputs were already held to their own bounds
    /// (`seats.census_ttl_s` and the rest) when it was computed.
    pub(crate) fn run(
        &self,
        shape: Shape,
        budget_s: f64,
        fresh_s: f64,
        now: f64,
        compute: impl FnOnce(Stage<'_>) -> Result<Value, String> + Send + 'static,
    ) -> Bounded {
        if fresh_s > 0.0 {
            let held = self
                .inner
                .last
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&shape)
                .map(|l| (l.completed_at, l.got.clone()));
            if let Some((at, got)) = held {
                if now - at <= fresh_s {
                    return Bounded::Done(Ok(got));
                }
            }
        }
        let flight = {
            let mut flights = self.inner.flights.lock().unwrap_or_else(|e| e.into_inner());
            match flights.get(&shape) {
                Some(f) => Arc::clone(f),
                None => {
                    let f = Arc::new(Flight {
                        state: std::sync::Mutex::new(FlightState { done: false, got: None, stage: "starting".to_owned() }),
                        cv: std::sync::Condvar::new(),
                        started: now,
                    });
                    flights.insert(shape.clone(), Arc::clone(&f));
                    let (fw, sh, inner) = (Arc::clone(&f), shape.clone(), Arc::clone(&self.inner));
                    let spawned = std::thread::Builder::new().name("capacity-board".into()).spawn(move || {
                        let set_stage = |text: &str| {
                            if let Ok(mut st) = fw.state.lock() {
                                st.stage = text.to_owned();
                            }
                        };
                        let stage: Stage<'_> = &set_stage;
                        // A panic inside the board read must never leave this shape's flight unfinished (no
                        // later call could ever start a worker for it again): turn it into the board's refusal.
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold("capacity-board", || compute(stage))))
                            .unwrap_or_else(|_| Err("the capacity board worker panicked".to_owned()));
                        if let Ok(ref got) = res {
                            let mut last = inner.last.lock().unwrap_or_else(|e| e.into_inner());
                            last.insert(sh.clone(), LastBoard { completed_at: unix_now(), got: got.clone() });
                        }
                        // Leave the map before marking done: a caller arriving after this pass finds no flight
                        // and starts a new worker, while every caller already waiting on this flight gets the
                        // answer from its state (cloned, never taken, so a joiner after `done` sees it too).
                        {
                            let mut flights = inner.flights.lock().unwrap_or_else(|e| e.into_inner());
                            if flights.get(&sh).is_some_and(|cur| Arc::ptr_eq(cur, &fw)) {
                                flights.remove(&sh);
                            }
                        }
                        {
                            let mut st = fw.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.got = Some(res);
                            st.done = true;
                        }
                        fw.cv.notify_all();
                    });
                    if let Err(e) = spawned {
                        let mut flights = self.inner.flights.lock().unwrap_or_else(|e| e.into_inner());
                        if flights.get(&shape).is_some_and(|cur| Arc::ptr_eq(cur, &f)) {
                            flights.remove(&shape);
                        }
                        drop(flights);
                        return Bounded::Done(Err(format!("no capacity board worker thread: {e}")));
                    }
                    f
                }
            }
        };
        let deadline = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(budget_s.max(0.0));
        let mut st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.done {
                return Bounded::Done(st.got.clone().unwrap_or_else(|| Err("the board worker left no answer".into())));
            }
            let now_i = std::time::Instant::now();
            if now_i >= deadline {
                break;
            }
            let (g, r) = flight.cv.wait_timeout(st, deadline - now_i).unwrap_or_else(|e| e.into_inner());
            st = g;
            if r.timed_out() && !st.done {
                break;
            }
        }
        let stage = st.stage.clone();
        drop(st);
        let age = (unix_now() - flight.started).max(0.0).round() as i64;
        let cause = format!(
            "{stage} did not answer within {}s (capacity.board_budget_s; started {}s ago); it keeps running and leaves its board for the next call",
            budget_text(budget_s),
            age
        );
        let last = self
            .inner
            .last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&shape)
            .map(|l| (l.completed_at, l.got.clone()));
        match last {
            Some((at, got)) => {
                let age_s = (unix_now() - at).max(0.0).floor() as i64;
                Bounded::Stale { got, stale: json!({"completed_at": at, "age_s": age_s, "why": cause}) }
            }
            None => Bounded::Warming { stage, cause },
        }
    }
}

/// One lazy snapshot per board, including failures. Hooked seats and fresh memos never initialize it.
struct HooklessSnapshot {
    rows: Vec<Value>,
    claims: Result<BTreeMap<String, i64>, String>,
}

fn hookless_running(
    call: &Verb,
    seat: &crate::capacity::Seat,
    now: f64,
    s: &Settings,
    flights: &DispatchReader,
    snapshot: &std::cell::OnceCell<Result<HooklessSnapshot, String>>,
) -> (Option<i64>, Option<String>, Option<String>, Option<i64>) {
    let Some(record) = seat.record.as_ref().and_then(Value::as_object) else {
        return (None, None, None, None);
    };
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if !fleetd_seats::recipe::hookless(harness, Some(record)) {
        return (None, None, None, None);
    }
    let snapshot = match snapshot.get_or_init(|| Ok(HooklessSnapshot { rows: flights()?, claims: hookless_claims(call, now) })) {
        Ok(snapshot) => snapshot,
        Err(why) => return (None, None, Some(format!("its open dispatch rows did not read ({why})")), None),
    };
    let part = fleetd_bones::seat_passes::hookless::dispatch_rows(&snapshot.rows, &seat.name, now, hookless_row_stale_factor(s));
    let mut whys = Vec::new();
    if let Some(reason) = part.unaged.first() {
        let n = part.unaged.len();
        let (suffix, word) = if n == 1 { ("", "it is") } else { ("s", "they are") };
        whys.push(format!("{n} dispatch row{suffix} cannot be aged ({reason}), so {word} counted as running"));
    }
    // Dispatch lanes and claim resources are distinct units. Each reader already deduplicates its own keys.
    let mut count = part.running.len() as i64;
    let sources = match &snapshot.claims {
        Ok(claims) => {
            count += claims.get(&seat.name.to_lowercase()).copied().unwrap_or(0);
            "dispatch rows, claims"
        }
        Err(why) if count == 0 => return (None, None, Some(why.clone()), None),
        Err(why) => {
            whys.push(why.clone());
            "dispatch rows"
        }
    };
    let why = (!whys.is_empty()).then(|| whys.join("; "));
    (Some(count), Some(sources.to_owned()), why, Some(part.stale.len() as i64))
}

fn hookless_row_stale_factor(s: &Settings) -> i64 {
    s.get("hookless.row_stale_factor")
        .as_i64()
        .filter(|n| *n >= 1)
        .unwrap_or(fleetd_bones::seat_passes::hookless::ROW_STALE_FACTOR)
}

/// The configured assistant call (`assistant.command`) the hooks count a pa call against (fleetd-hooks
/// `settle::record::mix`), read once per board. The board's own `Settings` answer a key's override or its shipped
/// default and carry no culture layer; `assistant.command`'s shipped default is empty and only a culture names it, so
/// this reads it through the one layered reader the settings door serves (project, host override, sibling cross-read,
/// culture, default). A settings that does not read is not a reason to refuse a board: the clause then names no
/// configured call, which is what a host that names none reads as.
fn assistant_call(state_root: &std::path::Path) -> Vec<String> {
    use fleetd_store::settings::{catalog::Catalog, products::Product, val};
    let words = Product::fleet(state_root, None, Catalog::shipped_fleet_arc()).lookup("assistant.command", None);
    val::as_list(&words.map(|(value, _)| value).unwrap_or(fleetd_store::settings::val::Value::Null))
        .map_or(Vec::new(), |xs| {
            xs.iter()
                .filter_map(|w| match w {
                    fleetd_store::settings::val::Value::Str(s) => Some(s.as_str()),
                    _ => None,
                })
                .filter(|w| !w.trim().is_empty())
                .map(str::to_owned)
                .collect()
        })
}

/// Count live resources by holder in the same global claims book the tasks duty reads.
fn hookless_claims(call: &Verb, now: f64) -> Result<BTreeMap<String, i64>, String> {
    let path = fleetd_infra::claimsbook::path(call.state_root)
        .map_err(|why| format!("its claims ledger did not read ({why})"))?;
    let bytes = match fleetd_infra::filecache::read_bounded(&path, 16 << 20) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("its claims ledger did not read ({e})")),
    };
    let doc: Map<String, Value> = match fleetd_infra::json::decode(&bytes) {
        Ok(doc) => doc,
        Err(_) => return Err("its claims ledger is not an object".to_owned()),
    };
    let mut counts = BTreeMap::new();
    for (key, row) in doc {
        if key != "_fence" && fleetd_infra::claimsbook::live(&row, now) {
            if let Some(holder) = row.get("holder").and_then(Value::as_str) {
                *counts.entry(holder.to_lowercase()).or_default() += 1;
            }
        }
    }
    Ok(counts)
}

pub fn serve(call: &Verb, rest: &[String]) -> CliAnswer {
    serve_in(call, rest, None, None)
}

pub(crate) fn serve_in(
    call: &Verb,
    rest: &[String],
    usage_slot: Option<UsageSlot>,
    pace: Option<Value>,
) -> CliAnswer {
    serve_held(call, rest, usage_slot, pace, None, None)
}

fn emit_board(got: &Value, stale: Option<&Value>, s: &Settings, json_out: bool, viewer: Option<&str>, seat: Option<&str>) -> CliAnswer {
    if json_out {
        return CliAnswer::out(0, vec![String::from_utf8_lossy(&fleetd_infra::json::encode(got).unwrap_or_default()).into()]);
    }
    let mut said = lines(got, s, viewer);
    if let Some(seat) = seat {
        said = seat_lines(got, &said, seat);
    }
    if let Some(st) = stale {
        let note = format!(
            "  UNKNOWN NOW: this is the board completed {}s ago; {}",
            st["age_s"],
            st["why"].as_str().unwrap_or_default()
        );
        if said.is_empty() { said.push(note); } else { said.insert(1, note); }
    }
    CliAnswer::out(0, said)
}

fn seat_lines(got: &Value, said: &[String], seat: &str) -> Vec<String> {
    let col = seat_name(seat);
    // The seat's family and the pool its ceiling draws, off the read this call already made.
    let row = got["projects"]
        .as_object()
        .into_iter()
        .flatten()
        .find_map(|(_, group)| {
            group["seats"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["seat"].as_str() == Some(seat))
        });
    let family = row.and_then(|r| r["family"].as_str());
    // The pool the seat's ceiling draws, by the room name the pool line prints (the pool's own `name`).
    let pool = row.and_then(|r| r["effective_cap_evidence"]["pool_id"].as_str().filter(|p| !p.is_empty()));
    let pool_head = pool.map(|p| format!("  pool {p} "));
    // A line begins with the seat when its first word is the seat's name (or its elided column form), whole: a longer
    // name sharing the prefix is another seat's line, never this seat's.
    let begins_with = |t: &str| {
        [seat, col.as_str()]
            .iter()
            .any(|p| t.strip_prefix(*p).is_some_and(|rest| rest.chars().next().is_none_or(char::is_whitespace)))
    };
    // The family's own mode lines: the family's word is the first word after `mode` or `loop`.
    let mode_of = family.map(|fam| {
        got["mode_lines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|l| {
                let t = l.trim_start();
                ["mode ", "loop "]
                    .iter()
                    .any(|kw| t.starts_with(kw) && t[kw.len()..].split_whitespace().next() == Some(fam))
            })
            .collect::<Vec<_>>()
    });
    // A "needs a brief" row of this seat: the row's own shape, `    <id> -> <seat> (owed by ...`.
    let brief = format!("-> {seat} (owed by ");
    said.iter()
        .filter(|l| {
            let t = l.trim_start();
            begins_with(t)
                || mode_of.as_ref().is_some_and(|ks| ks.iter().any(|k| *l == k))
                || pool_head.as_ref().is_some_and(|h| l.starts_with(h.as_str()))
                || l.contains(&brief)
        })
        .cloned()
        .collect()
}

pub(crate) fn serve_held(
    call: &Verb,
    rest: &[String],
    usage_slot: Option<UsageSlot>,
    pace: Option<Value>,
    go_slot: Option<GoSlot>,
    budget: Option<&Budget>,
) -> CliAnswer {
    if rest.iter().any(|a| a == "--help" || a == "-h" || a == "help") {
        return CliAnswer::out(0, vec!["usage: fleet capacity board [--seat NAME] [--mine] [--project P] [--all] [--json]".to_owned(),
                                             crate::capverbs::WIDTH_RULE.to_owned()]);
    }
    let flags = match crate::capverbs::guard("board", rest, &["--json", "--all", "--mine"], &["--project", "--seat"]) {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    let seat = match (flags.get("--seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()), flags.contains_key("--mine")) {
        (Some(name), _) => Some(name.to_owned()),
        (None, true) => call.caller.seat.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
        (None, false) => None,
    };
    if flags.contains_key("--mine") && seat.is_none() {
        return crate::capverbs::refuse(2, "no_seat", "fleet capacity board --mine: the call proved no seat".to_owned(), flags.contains_key("--json"));
    }
    let json_out = flags.contains_key("--json");
    let (want, all) = (flags.get("--project").and_then(Value::as_str), flags.contains_key("--all"));
    // Settings first: an override that does not read is refused at once, before any worker starts, and
    // `capacity.board_budget_s` is this call's own wait.
    let s_caller = match Settings::load(call.state_root) {
        Ok(s) => s,
        Err(why) => {
            if want.is_none() && !all {
                crate::usagefold::publish_seat_facts_error(call.state_root, &format!("settings unread ({why})"), call.now);
            }
            return crate::capverbs::refuse(1, "settings_unread", format!("fleet capacity board: UNKNOWN: settings unread ({why}); nothing read"), json_out);
        }
    };
    let budget_s = board_budget_s(&s_caller);
    let fresh_s = board_fresh_s(&s_caller);
    let want_owned = want.map(str::to_owned);
    let shape = Shape { verb: "board", project: want_owned.clone(), all };
    let (root, caller, now, deadline) = (call.state_root.to_path_buf(), call.caller.clone(), call.now, call.deadline);
    let sources = call.sources.clone();
    let compute = move |stage: Stage<'_>| -> Result<Value, String> {
        stage("the estate reads (Inputs::load)");
        let (inputs, shared) = Inputs::load_with_shared(&root, now);
        let s = match &inputs.settings {
            Ok(s) => s,
            Err(why) => return Err(format!("settings unread ({why})")),
        };
        let verb = Verb { state_root: &root, caller, stdin: None, now, sources: &sources, deadline };
        stage("the board (the task fold and the seat reads)");
        board(&verb, &inputs, shared, s, (want_owned.as_deref(), all), usage_slot.as_deref(), pace.as_ref(), go_slot.as_deref(), Some(stage))
    };
    let viewer = call.caller.seat.as_deref();
    let Some(budget) = budget else {
        return match compute(&|_| {}) {
            Ok(got) => emit_board(&got, None, &s_caller, json_out, viewer, seat.as_deref()),
            Err(why) => {
                if want.is_none() && !all {
                    crate::usagefold::publish_seat_facts_error(call.state_root, &why, call.now);
                }
                crate::capverbs::refuse(1, "roster_unread", format!("fleet capacity board: UNKNOWN: {why}"), json_out)
            }
        };
    };
    match budget.run(shape, budget_s, fresh_s, now, compute) {
        Bounded::Done(Ok(got)) => emit_board(&got, None, &s_caller, json_out, viewer, seat.as_deref()),
        Bounded::Done(Err(why)) => {
            if want.is_none() && !all {
                crate::usagefold::publish_seat_facts_error(call.state_root, &why, call.now);
            }
            crate::capverbs::refuse(1, "roster_unread", format!("fleet capacity board: UNKNOWN: {why}"), json_out)
        }
        Bounded::Stale { mut got, stale } => {
            got["stale"] = stale.clone();
            emit_board(&got, Some(&stale), &s_caller, json_out, viewer, seat.as_deref())
        }
        Bounded::Warming { cause, .. } => crate::capverbs::refuse(
            1,
            "board_warming",
            format!("fleet capacity board: UNKNOWN: the board is warming: {cause}"),
            json_out,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn board(
    call: &Verb,
    inputs: &Inputs,
    shared: Option<crate::capacity::SharedRoundReads>,
    s: &Settings,
    (want, all): (Option<&str>, bool),
    usage_slot: Option<&std::sync::Mutex<Option<(fleetd_infra::ledger_resume::LedgerCursor, crate::usagefold::MinutesFold)>>>,
    pace: Option<&Value>,
    go_slot: Option<&crate::goallowance::FoldSlot>,
    stage: Option<Stage<'_>>,
) -> Result<Value, String> {
    let now = call.now;
    if let Some(st) = stage { st("the seat roster (chat roster read)"); }
    let chat_roster = reading::roster_rows(&reading::chat_dir(call.sources.chat_dir.as_deref(), call.state_root), reading::roster_max(s))
        .map_err(|why| format!("the seat roster did not read ({why})"))?;
    // The merged room can read from another layer when the publication is missing. Keep the latter's status
    // for the no-meter fallback, from the same snapshot the door and modes use.
    let publication_why = shared.as_ref().and_then(|r| r.publication_fresh_until.as_ref().err()).cloned();
    let mut room = Room::load_with_shared(call.state_root, &inputs.settings, now, shared);
    // A negative count is unread, not spare capacity. Normalize once before modes, key headroom and project totals.
    if let Ok(memos) = &mut room.memos {
        for memo in memos {
            memo.running = memo.running.filter(|n| *n >= 0);
        }
    }
    if let Some(program) = call.sources.program.as_ref() {
        let mut asks = reading::roster_asks(inputs, &room, s);
        if crate::doorb::Mode::Shadow.anywhere(s) || crate::doorb::Mode::On.anywhere(s) {
            asks.extend(chat_roster.keys().cloned());
        }
        if !asks.is_empty() {
            let ask_vec: Vec<String> = asks.into_iter().collect();
            room.gone = reading::proven_gone(program(&ask_vec));
        }
    }
    let mut unread: Vec<String> = [inputs.register.as_ref().err(), inputs.catalog.as_ref().err()].into_iter().flatten().cloned().collect();
    unread.extend(inputs.clock.zone_note.clone());
    if let Some(why) = &inputs.pace_unread { unread.push(format!("pace lane cuts: {why}")); }
    unread.extend(room.unread.iter().cloned());
    let fresh = room.fresh(s, now);
    if let Err((_, why)) = &fresh {
        unread.push(format!("free-slots memos: {why}"));
    }
    let memos: Vec<&reading::Memo> = fresh.as_ref().map_or_else(|_| vec![], Clone::clone);
    // The held rows, the only ones the board reads: their statuses are read from this call's settings, so a change to
    // capacity.held_statuses moves the next board without a restart.
    let statuses = s.words("capacity.held_statuses");
    if let Some(st) = stage { st("the task fold (Sources::tasks)"); }
    let open = call.sources.tasks.as_ref().map_or_else(|| Err(NOT_BOUND.to_owned()), |read| read(&|pick| pick(&|r| open_status(r, &statuses))));
    if let Err(why) = &open {
        unread.push(format!("task fold: {why}"));
    }
    // The modes and the pools, over the round's one read.
    let refused: Vec<Option<String>> = memos.iter().map(|m| reading::refused_of(&room, &m.name)).collect();
    let spenders = reading::spenders(&memos, &refused, s);
    let pools: &[crate::pools::Pool] = room.pools.as_deref().unwrap_or_default();
    let roster = fresh.is_ok().then(|| reading::spend_roster(inputs, &room, s)).flatten();
    let modes = modes::modes_with_lanes(call.state_root, pools, &spenders, roster.as_deref(), room.prev.as_ref().map_err(String::as_str), &inputs.budgets, Some(room.lane_samples.as_ref()), s, now);
    let mut resolver = ProjectResolver::new(call.state_root);
    let finished = fleetd_tasks::finished::Finished::of(call.state_root,
        open.as_ref().ok().into_iter().flatten().filter_map(Value::as_object), now,
        std::time::Duration::from_secs(30), None);
    let want_key = want.map(|p| resolver.canonical(p));
    let register = inputs.register.as_ref().ok();
    if let Some(reg) = register {
        resolver.brief_cache.seed_families(
            reg.iter().filter_map(|(name, s)| s.family.as_deref().ok().map(|f| (name.as_str(), f))),
        );
    }
    resolver.brief_cache.seed_families(
        memos.iter().filter_map(|m| m.family.as_deref().map(|f| (m.name.as_str(), f))),
    );
    let unrecorded: Vec<crate::capacity::Seat> = chat_roster.keys().filter(|n| register.is_none_or(|r| !r.contains_key(*n)))
        .map(|n| crate::capacity::Seat::unrecorded(n)).collect();
    let seats: Vec<&crate::capacity::Seat> = chat_roster.keys()
        .filter_map(|n| register.and_then(|r| r.get(n)).or_else(|| unrecorded.iter().find(|x| &x.name == n)))
        .filter(|x| all || x.gone.is_none())
        .filter(|x| want_key.as_deref().is_none_or(|p| resolver.place(x, &memos) == p)).collect();
    let names: Vec<String> = seats.iter().map(|x| x.name.clone()).collect();
    if let Some(st) = stage { st("the seat verdicts (Sources::live)"); }
    let live = call.sources.live.as_ref().map(|read| read(&names));
    if let Some(st) = stage { st("the beacon verdicts (Sources::beacons)"); }
    let beacons = call.sources.beacons.as_ref().map(|read| read(&names, now));
    // The seat-exemption review the seat doctor reads too (fleetd_seats::exemptions): each seat's off-words and its
    // lapsed or expiring timed words on its own lines, and a RED or lapsed one whose seat the board does not show.
    // A register that did not read is already an unread line above; the review over it is not said twice.
    let exemptions = match exemptions_of(call, inputs, s) {
        Some(read) => read,
        None => Ok(Default::default()),
    };
    if let Err(why) = &exemptions {
        unread.push(format!("seat exemptions: {why}"));
    }
    let exemptions_elsewhere: Vec<String> = match (&exemptions, want) {
        (Ok(r), None) => {
            let off_board = |seat: &str| !names.iter().any(|n| n.eq_ignore_ascii_case(seat));
            let red = r.exemptions.iter().filter(|e| e.is_red() && off_board(&e.seat)).map(|e| e.line());
            red.chain(r.timed.iter().filter(|t| t.lapsed && off_board(&t.seat)).map(|t| t.line())).collect()
        }
        _ => Vec::new(),
    };
    let dated_words: Vec<Value> = match &exemptions {
        Ok(r) => r.dated.iter().map(|t| {
            let mut row = t.to_json();
            row.as_object_mut().map(|o| o.insert("line".into(), json!(t.line())));
            row
        }).collect(),
        Err(_) => Vec::new(),
    };
    let (th, burst_th) = (thresholds(s), burst_thresholds(s));
    let trait_rows = fleetd_seats::duty::role_trait_rows(call.state_root);
    // Each seat's tool mix and mood clause (fleetd_seats::toolmix, mood::ask_reads): over the seat-tools window, read
    // once per board, the mood history in one read for every seat.
    let tool_knobs = fleetd_seats::toolmix::Knobs::new(Some(&s.text(fleetd_seats::toolmix::DIR_KEY)),
        s.number(fleetd_seats::toolmix::WINDOW_KEY), s.number(fleetd_seats::toolmix::BUCKET_KEY));
    // The configured assistant call the hooks count a pa call against (settle/record.rs mix), read once per board through
    // the layered settings the hooks' own engine reads: this duty's flat overrides do not carry the culture layer, where
    // `assistant.command` is answered for the cultures that name one. A zero the board prints says which of the two it is.
    let assistant = assistant_call(call.state_root);
    let (mood_asks, mood_why) = fleetd_seats::mood::ask_reads(&call.state_root.join(".state"), &names, now - tool_knobs.window_s, now);
    if let Some(why) = mood_why {
        unread.push(format!("mood history: {why}"));
    }
    let (mut projects, mut hidden, mut visible) = (BTreeMap::<String, Vec<Value>>::new(), BTreeMap::<String, i64>::new(), Vec::new());
    for seat in seats {
        let (word, live_why) = match live.as_ref().map(|l| l.get(seat.name.as_str()).cloned()) {
            Some(Some(Ok(w))) if w.eq_ignore_ascii_case(fleetd_seats::state::ELSEWHERE) => {
                let node = call.sources.live_node.as_ref()
                    .and_then(|read| read(std::slice::from_ref(&seat.name)).remove(seat.name.as_str()));
                let why = match node {
                    Some(Ok(Some(node))) => Some(format!("it runs on {node}")),
                    Some(Ok(None)) | None => None,
                    Some(Err(why)) => Some(format!("its gate file would not say which computer: {why}")),
                };
                (Some(w), why)
            }
            Some(Some(Ok(w))) => (Some(w), None),
            Some(Some(Err(why))) => (None, Some(why)),
            Some(None) | None => (None, Some(NOT_BOUND.to_owned())),
        };
        if !all && word.as_deref().is_some_and(|w| HIDDEN.contains(&w.trim().to_lowercase().as_str())) {
            *hidden.entry(word.unwrap_or_default()).or_default() += 1;
            continue;
        }
        visible.push((seat, word, live_why));
    }
    let window_min = s.number("proxy429.window_min").filter(|n| *n >= 1.0 && n.fract() == 0.0)
        .map_or(crate::proxy429::DEFAULT_WINDOW_MIN, |n| n as i64);
    let proxy_status: BTreeMap<&str, Result<Option<String>, String>> = visible.iter().map(|(x, _, _)| (x.name.as_str(), no_proxy(x))).collect();
    let proxy_names: Vec<String> = proxy_status.iter().filter(|(_, r)| matches!(r, Ok(None))).map(|(n, _)| (*n).to_owned()).collect();
    let (reached_map, widths_map) = if proxy_names.is_empty() {
        (BTreeMap::new(), BTreeMap::new())
    } else {
        crate::proxy429::read_many_and_widths(call.state_root, s, &proxy_names, now, window_min)
    };
    let budget_seats: Vec<(String, Option<Value>)> = visible.iter().map(|(x, _, _)| (x.name.clone(), x.record.clone())).collect();
    let usage_fold = match usage_slot {
        Some(m) => crate::usagefold::fold_minutes(call.state_root, s, now, &mut m.lock().unwrap_or_else(|p| p.into_inner())),
        None => crate::usagefold::fold_minutes(call.state_root, s, now, &mut None),
    };
    let budgets = crate::keybudget::read(call.state_root, s, &budget_seats, usage_fold.as_ref(), now);
    // Each seat's door, read once: the rows print it and the ceilings bound each seat's share of its pool by it.
    let mut doors: BTreeMap<String, Door> = BTreeMap::new();
    let spenders: Vec<&crate::capacity::Seat> = chat_roster.keys()
        .filter_map(|n| register.and_then(|r| r.get(n)).or_else(|| unrecorded.iter().find(|x| &x.name == n)))
        .filter(|x| x.gone.is_none() && !room.gone.contains(&x.name)).collect();
    // What each seat's work asks for: the helpers it ran over the last hour (the lane-capacity ledger the modes are paced
    // by) and the ready rows it holds. Either one unread leaves the need unread.
    let ready_words = s.words("capacity.width_ready_statuses");
    // The share each seat was last given, and the one a step is measured from, held for one dwell.
    let given = crate::usagefold::published_shares(call.state_root, now);
    let dwell = s.number("capacity.mode_min_dwell_s").unwrap_or_default().max(0.0);
    let lane_step = s.number("capacity.lane_step_max")
        .or_else(|| Settings::empty().number("capacity.lane_step_max"))
        .filter(|n| *n >= 1.0)
        .map(|n| n as i64);
    let mut steps: BTreeMap<String, (i64, f64)> = BTreeMap::new();
    let mut owned = Vec::with_capacity(spenders.len());
    for x in &spenders {
        let memo = memos.iter().find(|m| m.name.eq_ignore_ascii_case(&x.name));
        let limit = doors.entry(x.name.clone()).or_insert_with(|| door_of(inputs, &x.name)).0.limit.clone();
        // A seat keeps no constant lane while at rest, refused, or its live word reads it stopped (crate::ceilings `parked`).
        let rested = matches!(fleetd_seats::wake::read::rest_record(call.state_root, &x.name),
                              fleetd_seats::wake::Reader::Read(rec) if !fleetd_seats::wake::rest::over(&rec, now));
        let stopped = live.as_ref().and_then(|l| l.get(x.name.as_str())).and_then(|w| w.as_ref().ok())
            .is_some_and(|w| HIDDEN.contains(&w.trim().to_lowercase().as_str()));
        let parked = rested || stopped || reading::refused_of(&room, &x.name).is_some();
        let ran = room.seat_helpers.get(&x.name).and_then(|points| {
            let hour: Vec<f64> = points.iter().filter(|(at, _)| *at >= now - 3600.0).map(|(_, n)| *n).collect();
            (!hour.is_empty()).then(|| (hour.iter().sum::<f64>() / hour.len() as f64).ceil() as i64)
        });
        // Counted only for a seat that will take a share: a memo and hours of samples, not parked.
        let asks = ran.is_some() && !parked && memo.and_then(|m| m.running).is_some();
        let ready = open.as_ref().ok().filter(|_| asks).map(|rows| {
            let project = resolver.place(x, &memos);
            let fam = memo.and_then(|m| m.family.as_deref()).or_else(|| x.family.as_deref().ok());
            startable_rows_for(rows, &x.name, &project, fam, x.record.as_ref(), &mut resolver, &ready_words, s, now, &finished)
        });
        let need = ran.zip(ready).map(|(ran, rows)| ran + rows);
        let word = inputs.own_word(&x.name).is_some();
        let step = given.get(&x.name).filter(|_| need.is_some() && !word)
            .map(|(had, from)| step_anchor(*had, *from, dwell, now));
        if let Some(step) = step {
            steps.insert(x.name.clone(), step);
        }
        owned.push((x.name.clone(), memo.and_then(|m| m.family.clone()).or_else(|| x.family.clone().ok()),
                    memo.and_then(|m| m.project.clone()).or_else(|| x.project.clone()),
                    x.record.as_ref().and_then(|r| r["role"].as_str().map(str::to_owned)), limit, memo.and_then(|m| m.running), parked,
                    need, word));
    }
    let ceiling_seats: Vec<crate::ceilings::Seat<'_>> = owned.iter().map(|(name, family, project, role, limit, running, parked, need, word)| crate::ceilings::Seat {
        name: name.as_str(), family: family.as_deref(), project: project.as_deref(), role: role.as_deref(),
        cap: match limit { Limit::Lanes(n) => i64::try_from(*n).ok(), _ => None }, uncapped: matches!(limit, Limit::Uncapped), running: *running,
        parked: *parked, need: *need, word: *word, step_from: steps.get(name).map(|(from, _)| *from),
    }).collect();
    let publication = room.pools.as_ref().err().or(publication_why.as_ref()).map_or(Ok(()), |why| Err(why.as_str()));
    // A local seat's ceiling follows its engine's per-lane speed (crate::localmeter) where its meter file names it. The
    // meter file lives under HOME; the previous ceiling steps from `<state root>/.state` (crate::localmeter read_prev).
    let ceilings = crate::ceilings::apply_minute_lanes(
        crate::ceilings::seat_caps(&ceiling_seats, publication, &modes, &budgets, s),
        &ceiling_seats,
        pace,
        s,
    );
    let ceilings = crate::localmeter::apply(ceilings,
                                            &ceiling_seats, call.state_root,
                                            &std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default(), now, s);
    let publish_facts = want.is_none() && !all;
    let model_tail = publish_facts
        .then(|| s.number("seats.transcript_tail_bytes").filter(|n| *n > 0.0).map(|n| n as usize))
        .flatten();
    let mut seat_models: BTreeMap<String, String> = BTreeMap::new();
    let mut seat_taken: BTreeMap<String, i64> = BTreeMap::new();
    let mut living_seats: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut startable_rows: Vec<Value> = Vec::new();
    let hookless = std::cell::OnceCell::new();
    let front_seats = s.path(call.state_root, "planner.front_seats_dir");
    let drain_h = s.number(fleetd_seats::relaunchqueue::FRESH_START_DRAIN_H)
        .unwrap_or(fleetd_seats::relaunchqueue::FRESH_START_DRAIN_DEFAULT_H);
    for (seat, word, live_why) in visible {
        let name = seat.name.as_str();
        let is_hidden = word.as_deref().is_some_and(|w| HIDDEN.contains(&w.trim().to_lowercase().as_str()));
        if seat.gone.is_none() && !is_hidden && !room.gone.contains(name) {
            living_seats.insert(name.to_owned());
        }
        let memo = memos.iter().find(|m| m.name.eq_ignore_ascii_case(name));
        if let Some(model) = model_tail.and_then(|tail| fleetd_seats::facts::seat_model(seat.record.as_ref(), tail)) {
            seat_models.insert(name.to_owned(), model);
        }
        let (cap, cap_share, qualification, width_evidence) = doors.remove(name).unwrap_or_else(|| door_of(inputs, name));
        // The proxy-log width follower over the seat's own proxy answers, when the seat runs a proxy: the board's cap
        // provenance reads the window's own request and 429 counts, never the door's unmeasured width placeholder.
        let width_evidence = match (proxy_status.get(name), widths_map.get(name)) {
            (Some(Ok(None)), Some(w)) => crate::proxy429::width_evidence(w),
            _ => width_evidence,
        };
        let (lanes, cap_source, cap_why) = match cap.limit {
            Limit::Lanes(n) => (Some(n), Some(cap.source), None),
            Limit::Uncapped => (None, Some(cap.source), None),
            Limit::Unknown => (None, None, Some(cap.source)),
        };
        // The slots memo measures running work. It cannot rename a registered seat or undo a refused family.
        let family = seat.family.clone().ok();
        // The capacity class may come from the launcher (e.g. agy -> antigravity).
        // Display only a recorded identity that passed the register's checks.
        let registered_family = seat.record.as_ref().and_then(Value::as_object)
            .and_then(|record| fleetd_seats::seatwords::registered_family(name, record))
            .filter(|word| Some(*word) == family.as_deref());
        let running = memo.and_then(|m| m.running);
        let (running, stale, running_why) = match (running, call.sources.dispatch.as_ref()) {
            (None, Some(flights)) => {
                let (count, sources, hwhy, hstale) = hookless_running(call, seat, now, s, flights, &hookless);
                match count {
                    Some(count) => {
                        let note = hwhy.as_deref().map_or_else(String::new, |w| format!("; {w}"));
                        let stale_note = hstale.filter(|n| *n > 0).map_or_else(String::new, |n| format!(", {n} stale past the age bound"));
                        (Some(count), hstale, Some(format!("hookless seat, {count} in flight ({}){stale_note}{note}", sources.unwrap_or_default())))
                    }
                    None => (None, None, hwhy),
                }
            }
            _ => (running, None, None),
        };
        let (mine, finished_mine): (Option<Vec<String>>, Option<Vec<String>>) = match open.as_ref() {
            Ok(open) => {
                let (mut ids, mut fin): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
                for r in open.iter().filter(|r| r["owner"].as_str() == Some(name)) {
                    let id = py(&r["id"]);
                    if r.as_object().is_some_and(|m| finished.row(m)) { fin.push(id); } else { ids.push(id); }
                }
                ids.sort(); fin.sort();
                (Some(ids), Some(fin))
            }
            Err(_) => (None, None),
        };
        let held = mine.as_ref().map(|m| m.len() as i64);
        let rested = match fleetd_seats::wake::read::rest_record(call.state_root, name) {
            fleetd_seats::wake::Reader::Read(rec) if !fleetd_seats::wake::rest::over(&rec, now) => Some(rec),
            _ => None,
        };
        let plan = ceilings.get(name).cloned()
            .unwrap_or_else(|| crate::ceilings::Ceiling { why: Some(no_ceiling(word.as_deref())), ..Default::default() });
        let planned = plan.cap;
        // The plan's split of its family's lanes is not this seat's number when its own word stands over it: the door
        // admits the word's width, and `Inputs::width_over_plan` is the one reading the mode messages ask
        // (modetell.rs seat_text) and the one the mode lines below already print as "in force by a word". A WALLED, EMPTY
        // or RESERVED family admits no lane whatever the word says; a key pool, an unmetered seat and a reading with no
        // number keep theirs. The plan's own number stays in `plan_cap`; a binding spawn roof names its source.
        let ceiling = match plan.mode.as_deref().filter(|m| !crate::modes::LOUD.contains(m))
            .and_then(|_| inputs.word_over_plan(name, plan.cap)) {
            Some(PlanOverride::Roof(roof)) => {
                let mut shown = plan;
                shown.cap = Some(roof.lanes as i64);
                shown.source = Some(format!("door_b {}", roof.source));
                shown
            }
            Some(PlanOverride::Word(n, until)) => {
                let mut shown = plan;
                shown.cap = Some(n as i64);
                shown.source = Some(match until {
                    Some(until) => format!("in force by a word: {n} until {until}"),
                    None => format!("in force by a word: {n}"),
                });
                shown
            }
            None => plan,
        };
        // Where a word's width stands over the plan's split, the split stays on the row beside the door's number: the two
        // are different questions, and a reader that asks for the plan's arithmetic must not be handed the door's. Only
        // when they differ, so a seat with no word, and a seat whose plan already is its number, gets no such field.
        let plan_cap = planned.filter(|p| ceiling.cap != Some(*p));
        let parked = memo.and_then(|m| m.waiting);
        let parked_x = crate::ceilings::parked_x(s, Some(name), family.as_deref());
        if let Some(taken) = memo.and_then(|m| m.taken(s)).or(running) {
            seat_taken.insert(name.to_owned(), taken);
        }
        let available = crate::ceilings::free_of(ceiling.cap, running, parked, parked_x);
        let uncapped = ceiling.fallback && lanes.is_none() && cap_why.is_none();
        let stalled: Option<String> = match &rested {
            Some(_) => None,
            None => match beacons.as_ref().and_then(|b| b.get(name)) {
                Some(Some((verdict, _))) if fleetd_seats::wake::beacon::unreachable(verdict, true) => Some("its beacon is down".to_owned()),
                _ => None,
            },
        };
        let seat_project = resolver.place(seat, &memos);
        let ready: ReadyRows = open.as_ref().ok().map(|rows| {
            let mask = startable_mask(rows, name, &seat_project, family.as_deref(), seat.record.as_ref(), &mut resolver, &s.words("capacity.width_ready_statuses"), s, now, &finished);
            let mut count = 0i64;
            for (row, ok) in rows.iter().zip(mask) {
                if ok {
                    count += 1;
                    startable_rows.push(row.clone());
                }
            }
            count
        });
        // What would start: lane-fill's own answer where it starts this seat's rows itself.
        let (ready, waits_said) = match call.sources.fill.as_ref().filter(|_| ready.is_some_and(|n| n > 0)) {
            Some(fill) => starter_ready(call.state_root, ready, &fill(name, now)),
            None => (ready, String::new()),
        };
        let fresh_drain = fleetd_seats::relaunchqueue::fresh_start_drain(&front_seats, name, now, drain_h);
        // Why every place it has free is held, whatever its pool gives: a rest, no way to wake it, a fresh start, its waits.
        let mut hold = match (&rested, &stalled, &fresh_drain) {
            (Some(rest), ..) => Some(rest_hold(rest)),
            _ if reading::refused_of(&room, name).is_some() => Some(("walled", None)),
            (None, Some(_), _) => Some(("unreachable", None)),
            (None, None, Some(fleetd_seats::relaunchqueue::FreshStartDrain::Draining { .. })) => Some(("fresh-start", None)),
            _ => None,
        };
        let rested = rested.map(|rest| fleetd_seats::wake::rest::phrase_named(&rest, &fleetd_seats::wake::rest::owner_names(call.state_root)));
        let (load, load_why, load_more) = match &rested {
            Some(r) => (if fleetd_seats::wake::rest::says_answers(r) { ANSWERS } else { "PARKED" }.to_owned(), r.clone(), None),
            None if stalled.is_some() => ("STALLED".to_owned(), stalled.clone().unwrap_or_default(), None),
            None => match &fresh_drain {
                Some(fleetd_seats::relaunchqueue::FreshStartDrain::Draining { why, .. }) => ("OK".to_owned(), why.clone(), None),
                other => {
                    let finish = finish_first(running, parked, s);
                    if finish.is_some() { hold = Some(("machine", None)); }
                    let (word, mut why, more) = match finish {
                        Some(why) => ("OK".to_owned(), why, None),
                        None => {
                            let role = seat.record.as_ref().and_then(|r| r["role"].as_str());
                            let th = if bursts(family.as_deref(), role, s) { &burst_th } else { &th };
                            load_verdict_ready(running, available, held, th, uncapped, ceiling.cap, ready,
                                               load_posture(&trait_rows, name, role))
                        }
                    };
                    why.push_str(&waits_said);
                    if let Some(fleetd_seats::relaunchqueue::FreshStartDrain::Expired { why: expired, .. }) = other {
                        why = format!("{why}; {expired}");
                    }
                    (word, why, more)
                }
            },
        };
        let reached_429 = match proxy_status.get(name) {
            Some(Ok(Some(why))) => crate::proxy429::no_proxy_value(name, why.as_str(), window_min),
            Some(Err(why)) => crate::proxy429::unknown_value(Some(name), why.as_str(), window_min),
            _ => reached_map.get(name).cloned().unwrap_or_else(|| crate::proxy429::unknown_value(Some(name), "no reached-429 reading", window_min)),
        };
        let mut row = json!({
            "seat": name, "project": &seat_project, "family": family, "registered_family": registered_family,
            "role": seat.record.as_ref().map(|r| r["role"].clone()),
            "upstream_model": seat.record.as_ref().map(|r| r["upstream_model"].clone()),
            "live": word, "live_why": live_why, "klass": klass(family.as_deref(), lanes, cap_why.is_some(), inputs, &modes, s),
            "running": running, "parked": parked, "alive_limit": ceiling.cap.map(|c| crate::ceilings::alive_limit(c, parked_x)), "cap": lanes, "cap_source": cap_source, "cap_share": cap_share, "cap_why": cap_why,
            "qualification": qualification, "width_evidence": width_evidence,
            "authorized_uncapped": lanes.is_none() && cap_why.is_none(), "effective_cap": ceiling.cap, "effective_why": ceiling.why,
            "effective_cap_evidence": ceiling.to_json(running), "available": available,
            "overcommitted": crate::ceilings::over_of(ceiling.cap, running, parked, parked_x), "reached_429": reached_429,
            "held_rows": held, "held_ids": mine,
            "finished_rows": finished_mine.as_ref().map(|m| m.len() as i64), "finished_ids": finished_mine,
            "memo_age_s": memo.map(|m| ((now - m.at) * 10.0).round() / 10.0),
            "load": load, "load_why": load_why, "load_more": load_more,
        });
        row["cap_provenance"] = json!(cap_provenance(&row));
        // Not for a seat that does not run here: no place of it stands free, and nothing holds one.
        let away = rested.is_none() && word.as_deref().map(str::trim).is_some_and(|w| w == fleetd_seats::state::ELSEWHERE || HIDDEN.contains(&w.to_lowercase().as_str()));
        if let Some(places) = free_places(&row, &ceiling, parked_x, ready, th.own, hold).filter(|_| !away) {
            row["free_places"] = places;
        }
        if let Some(drain) = &fresh_drain {
            row["fresh_start_drain"] = match drain {
                fleetd_seats::relaunchqueue::FreshStartDrain::Draining { why, since, bound_h } => {
                    json!({"state": "draining", "why": why, "since": since, "bound_h": bound_h})
                }
                fleetd_seats::relaunchqueue::FreshStartDrain::Expired { why, since, bound_h } => {
                    json!({"state": "expired", "why": why, "since": since, "bound_h": bound_h})
                }
            };
        }
        if let Some(would) = ceiling.would {
            row["planner_would_give"] = json!(would);
        }
        if let Some(planned) = plan_cap {
            row["plan_cap"] = json!(planned);
        }
        if let Some((from, at)) = steps.get(name).and_then(|anchor| persist_step(ceiling.cap, *anchor, lane_step)) {
            (row["step_from"], row["step_at"]) = (json!(from), json!(at));
        }
        // A cap that fell because a time-bounded word ended says which word and when (capexpiry.rs); the cap itself is
        // the one the door enforces now, so this is a note beside it, never an unread cap (cap_why).
        // Present only when a word ended, so a board with no ended word answers byte for byte as before.
        if let Some(ended) = crate::capexpiry::expired_word(inputs, name, family.as_deref()) {
            row["cap_expired"] = json!(ended);
        }
        if let Some(st) = stale {
            row["stale"] = json!(st);
        }
        match running_why {
            Some(why) => row["running_why"] = json!(why),
            None if running.is_none() => {
                let last = room.memos.as_ref().ok().and_then(|all| all.iter().find(|m| m.name.eq_ignore_ascii_case(name))?.last_said(now));
                row["running_why"] = json!(format!("no fresh free-slots memo (the hook host writes one at the seat's next event{})", last.map_or_else(String::new, |last| format!("; {last}"))));
            }
            None => {}
        }
        match rested {
            Some(r) => row["rested"] = json!(r),
            None => match beacons.as_ref().and_then(|b| b.get(name)) {
                Some(Some((verdict, why))) => {
                    row["beacon"] = json!(verdict);
                    if let Some(st) = &stalled {
                        row["stalled"] = json!(st);
                    } else {
                        row["beacon_why"] = json!(why);
                    }
                }
                _ => {
                    row["beacon"] = json!(Value::Null);
                    row["beacon_why"] = json!(BEACON_UNREAD);
                }
            },
        }
        // Present only when an off-word names the seat, so a board with none answers byte for byte as before.
        if let Ok(r) = &exemptions {
            let mine: Vec<String> = r.exemptions.iter().filter(|e| e.seat.eq_ignore_ascii_case(name)).map(|e| e.line()).collect();
            if !mine.is_empty() {
                row["exemptions"] = json!(mine);
            }
            let timed: Vec<String> = r.timed.iter().filter(|t| t.seat.eq_ignore_ascii_case(name)).map(|t| t.line()).collect();
            if !timed.is_empty() {
                row["timed_words"] = json!(timed);
            }
        }
        row["tools"] = fleetd_seats::toolmix::read(call.state_root, &tool_knobs, name, now);
        row["tools_words"] = json!(fleetd_seats::toolmix::words(&tool_knobs, &row["tools"], &assistant));
        row["mood_asks"] = mood_asks.get(name).cloned().unwrap_or(Value::Null);
        projects.entry(seat_project).or_default().push(row);
    }
    let lend_rules = crate::lend::parse_rules(call.state_root, s);
    let borrowing = if lend_rules.is_empty() {
        BTreeMap::new()
    } else {
        let mut seat_lend_info: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
        for x in &spenders {
            let memo = memos.iter().find(|m| m.name.eq_ignore_ascii_case(&x.name));
            let proj = resolver.place(x, &memos);
            let fam = memo.and_then(|m| m.family.clone()).or_else(|| x.family.clone().ok());
            seat_lend_info.insert(x.name.clone(), (proj, fam));
        }
        let borrowing = crate::lend::project_borrowing(call.state_root, &lend_rules, open.as_deref().ok(), &seat_lend_info, s);
        for proj in borrowing.keys() {
            if want_key.as_deref().is_none_or(|p| p == proj) {
                projects.entry(proj.clone()).or_default();
            }
        }
        borrowing
    };
    let mut by_project: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for r in open.as_ref().map_or(&[][..], Vec::as_slice) {
        let key = r["project"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map_or_else(|| UNPLACED.to_owned(), |p| resolver.canonical(p));
        by_project.entry(key).or_default().push(r);
    }
    let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
    let grace_h = s.number(fleetd_tasks::brief::GRACE_H_KEY).unwrap_or(fleetd_tasks::brief::DEFAULT_GRACE_H);
    let mut seat_families: BTreeMap<String, String> = BTreeMap::new();
    for group_rows in projects.values() {
        for r in group_rows {
            if let (Some(seat), Some(fam)) = (r["seat"].as_str(), r["family"].as_str()) {
                seat_families.insert(seat.to_ascii_lowercase(), fam.to_owned());
            }
        }
    }
    if let Some(reg) = register {
        for (name, seat) in reg {
            if let Ok(fam) = seat.family.as_deref() {
                seat_families.entry(name.to_ascii_lowercase()).or_insert_with(|| fam.to_owned());
            }
        }
    }
    let brief_candidate_ids: Vec<String> = open
        .as_ref()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|r| !r.as_object().is_some_and(|m| finished.row(m)) && r["kind"].as_str().is_none_or(|k| k.is_empty() || k == "task"))
        .filter(|r| {
            r["owner"]
                .as_str()
                .and_then(|o| seat_families.get(&o.to_ascii_lowercase()))
                .is_some_and(|fam| fleetd_tasks::brief::policy_for_family(Some(fam), &tier_words) == fleetd_tasks::brief::Policy::Brief)
        })
        .filter_map(|r| r["id"].as_str().map(str::to_owned))
        .collect();
    let makers_map: BTreeMap<String, String> = if brief_candidate_ids.is_empty() {
        BTreeMap::new()
    } else {
        call.sources.makers.as_ref().map(|f| f(&brief_candidate_ids)).unwrap_or_default()
    };
    let mut groups = Map::new();
    for (key, mut rows) in projects {
        rows.sort_by(|a, b| a["seat"].as_str().cmp(&b["seat"].as_str()));
        let totals = totals(&rows);
        let counts: Map<String, Value> =
            LOAD_WORDS.iter().map(|w| ((*w).to_owned(), rows.iter().filter(|r| r["load"] == *w).count()))
                // Counted only where one stands, so a board with none answers as before.
                .filter(|(w, n)| *n > 0 || w != ANSWERS).map(|(w, n)| (w, json!(n))).collect();
        let needs: Vec<Value> = rows.iter().filter(|r| r["load"] == "NEEDS WORK" && !r["load_more"].is_null())
            .map(|r| json!({"seat": r["seat"], "more": r["load_more"]})).collect();
        let mine = by_project.get(&key).map_or(&[][..], Vec::as_slice);
        let (ledger, priorities) = match &open {
            Ok(_) => (json!(mine.len()), priorities(mine, &totals, s)),
            Err(_) => (Value::Null, Value::Null),
        };
        let proj_lead = call.sources.lead_of.as_ref().and_then(|f| f(&key).ok());
        let mut needs_brief: Vec<Value> = Vec::new();
        if open.is_ok() && !tier_words.is_empty() {
            for r in mine {
                let Some(map) = r.as_object() else { continue };
                if map.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
                    continue;
                }
                let Some(owner) = map.get("owner").and_then(Value::as_str).map(str::trim).filter(|o| !o.is_empty()) else {
                    continue;
                };
                let Some(fam) = seat_families.get(&owner.to_ascii_lowercase()) else { continue };
                if fleetd_tasks::brief::policy_for_family(Some(fam), &tier_words) != fleetd_tasks::brief::Policy::Brief {
                    continue;
                }
                let (check, verdict) = fleetd_tasks::brief::gate_row_cached(
                    call.state_root,
                    map,
                    Some(fam),
                    &tier_words,
                    grace_h,
                    now,
                    &finished,
                    &mut resolver.brief_cache,
                );
                let (missing, age_s, enforced, grace_rem) = match verdict {
                    fleetd_tasks::brief::GateVerdict::Allow => continue,
                    fleetd_tasks::brief::GateVerdict::Stop { missing, age_s } => (missing, age_s, true, None),
                    fleetd_tasks::brief::GateVerdict::Grace { missing, remaining_s, age_s } => (missing, age_s, false, Some(remaining_s)),
                };
                let id = map.get("id").and_then(Value::as_str).unwrap_or("");
                let maker = makers_map.get(id).map(String::as_str).or_else(|| {
                    (map.get("ev").and_then(Value::as_str) == Some("add"))
                        .then(|| map.get("by").and_then(Value::as_str))
                        .flatten()
                });
                let maker_fam = maker.and_then(|m| seat_families.get(&m.to_ascii_lowercase())).map(String::as_str);
                let owed = fleetd_tasks::brief::owed_by(maker, proj_lead.as_deref(), maker_fam, &tier_words, owner);
                needs_brief.push(json!({
                    "id": id,
                    "seat": owner,
                    "family": fam,
                    "owed_by": owed,
                    "age_s": age_s.round() as i64,
                    "missing": missing,
                    "self_brief_ignored": check.self_brief_ignored,
                    "enforced": enforced,
                    "grace_remaining_s": grace_rem.map(|r| r.round() as i64),
                }));
            }
            needs_brief.sort_by(|a, b| {
                b["age_s"].as_i64().unwrap_or(0).cmp(&a["age_s"].as_i64().unwrap_or(0))
                    .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
            });
        }
        let mut group_doc = json!({"seats": rows, "totals": totals, "counts": counts, "needs_work": needs, "ledger": ledger,
                                   "priorities": priorities});
        if !needs_brief.is_empty() {
            group_doc["needs_brief"] = Value::Array(needs_brief);
        }
        if let Some(pb) = borrowing.get(&key) {
            group_doc["borrowing"] = pb.to_json();
        }
        groups.insert(key, group_doc);
    }
    let shown: Vec<&crate::pools::Pool> = pools.iter().filter(|p| shown(p)).collect();
    // The unread pools of retired accounts, folded into one line at render (--all lists each): the modes judged above keep
    // every family, so a hard reserve's held mode is unchanged, and the JSON keeps every pool and mode.
    let folded = if all { Vec::new() } else { fold_unread(&shown, register, &room.gone, s, now) };
    let lined: Vec<&crate::pools::Pool> = shown.iter().copied().filter(|p| !folded.iter().any(|(f, _)| f.name == p.name)).collect();
    let folded_modes: Vec<&modes::Mode> = modes.values().filter(|m| m.mode == "UNKNOWN" && !m.pools.is_empty()
        && m.pools.iter().all(|n| folded.iter().any(|(f, _)| f.name == *n))).collect();
    let extra_rooms = meters::keyspend_allowance_rooms(call.state_root, s, now);
    let pools_val = match &room.pools {
        Ok(_) => {
            // The seats the planner places on each pool by family (crate::ceilings::declared_seats), beside the room's own
            // proven draw, which the pacing keeps reading alone; a family with seats and no meter gets its own unmetered room.
            let declared = crate::ceilings::declared_seats(&ceiling_seats, publication, &modes, &budgets, s);
            let mut r: Vec<Value> = shown.iter().map(|p| {
                let mut room = p.room.clone();
                room.insert("declared_seats".into(), json!(declared.by_pool.get(&p.name).map_or(&[][..], Vec::as_slice)));
                Value::Object(room)
            }).collect();
            if s.flag("capacity.unmetered_pool_rooms") {
                r.extend(declared.unmetered.iter().map(|(family, names)| crate::ceilings::unmetered_room(family, names)));
            }
            r.extend(extra_rooms);
            json!({"rooms": r, "unread": pools.len() - shown.len(), "why": null})
        }
        Err(why) if !extra_rooms.is_empty() => json!({"rooms": extra_rooms, "unread": 0, "why": why}),
        Err(why) => json!({"rooms": null, "unread": 0, "why": why}),
    };
    // Each family's lines, its first naming the live seats of the family whose own word stands over the plan's number.
    let mode_lines = room.pools.as_ref().ok().map(|_| modes.values()
        .filter(|m| !folded_modes.iter().any(|f| f.family == m.family))
        .flat_map(|m| {
            let base = m.family.split('@').next().unwrap_or(&m.family);
            let by_word: Vec<String> = groups.values().filter_map(|g| g["seats"].as_array()).flatten()
                .filter(|r| modes::spends_parts(r["family"].as_str(), r["project"].as_str(), base, &m.members, m.project.as_deref(),
                                                &m.not_projects, s, false))
                .filter_map(|r| r["seat"].as_str().filter(|name| living_seats.contains(*name)))
                .filter_map(|name| inputs.width_over_plan(name, m.lanes).map(|(n, _)| format!("{name} {n}")))
                .collect();
            let mut lines = m.lines();
            if let Some(first) = lines.first_mut().filter(|_| !by_word.is_empty()) {
                first.push_str(&format!(", in force by a word: {}", by_word.join(", ")));
            }
            lines
        })
        .collect::<Vec<_>>());
    let mut doc = json!({
        "at": now, "basic": true, "projects": groups, "unread": unread, "hidden": hidden,
        "pools": pools_val,
        "modes": modes.values().map(modes::Mode::to_json).collect::<Vec<_>>(),
        "mode_lines": mode_lines,
        "pool_lines": match &room.pools {
            Ok(_) => {
                // Keep account-local events, but use the mode's judgement exactly once for the
                // joint week. Neither the pane's 24h burn nor the burst view gets another vote.
                let week = modes.get("antigravity").filter(|m| m.weekly_group.is_some());
                let mut lines = rooms::pool_lines(&lined, pools.len() - shown.len(), s, now, |p| {
                    let mut events = modes::sense(p, s, now);
                    // A family whose mode counts promised room also says this pool's overspend on that room: the break-even the mode
                    // reads and the mode's own verdict, BESIDE the raw forecast's. The raw verdict stays: the promised room counts
                    // each earned reset as a whole pool's weekly (+100) though a credit held by a small member restores only that
                    // member's share, so dropping the raw OVERSPEND would hide a real overspend until earned resets are sized by their
                    // holder.
                    let all: &[crate::pools::Pool] = room.pools.as_deref().unwrap_or_default();
                    let raw = events.iter().any(|(kind, _)| kind == "overspend");
                    let counted = modes.values().find_map(|m| modes::counted(p, m, all, s, now).map(|c| (m, c)))
                        .filter(|(_, (_, over))| raw || over.is_some());
                    if let Some((m, (even, over))) = counted {
                        let even = even.map_or_else(|| "UNKNOWN (the adjusted walk did not run)".to_owned(), |e| format!("{e:.2}%/h"));
                        events.push(("counted".to_owned(), format!("the {} mode counts +{}% promised room beside this reading; on it the \
break-even is {even} (the raw reading's verdict stays beside it)", m.family, crate::rooms::g(m.promised_pct))));
                        events.extend(over.map(|w| ("overspend".to_owned(), w)));
                    }
                    if let Some(group) = week.and_then(|m| m.weekly_group.as_deref()) {
                        let same = |k| p.room.get(k).and_then(Value::as_str).is_some_and(|g| g.eq_ignore_ascii_case(group));
                        if (same("quota_group") && p.room.contains_key("account") && !p.homed) || (same("burst_of") && p.room.contains_key("weekly_view")) {
                            events.retain(|(kind, _)| kind != "overspend");
                        }
                    }
                    events
                });
                if let Some(m) = week {
                    lines.extend(m.events.iter().filter(|(kind, _)| kind == "overspend").map(|(_, why)| format!("    OVERSPEND: {why}")));
                }
                lines.extend(folded_line(&folded, folded_modes.len(), s));
                lines.extend(crate::offboard::offboarded_line(&room.offboarded));
                lines.extend(crate::offboard::unused_line(&room.unused_accounts));
                lines
            }
            Err(why) => vec![format!("  pools UNKNOWN: {why}")],
        },
        "budgets": budgets,
        "key429": key429_read(call.state_root),
        "go_limits": go_limits_read(call.state_root, s, now),
        "family_lanes": family_rows(call, inputs, s, &groups, room.pools.as_deref().ok(), pace),
        "spend_notes": meters::keyspend_notes(call.state_root, s, now),
        "go_usage": go_usage(call.state_root, s, now, go_slot),
    });
    // The API-credit accounts the door gates by (crate::apicredit), read once with the inputs; a board with no budget word
    // carries no block, as it carried none before the setting.
    if !inputs.credit.accounts.is_empty() || !inputs.credit.unread_words.is_empty() {
        doc["api_credit"] = inputs.credit.json();
    }
    if !folded.is_empty() {
        doc["folded"] = json!(folded.iter().map(|(p, why)| json!({"pool": p.name, "family": p.family, "why": why})).collect::<Vec<_>>());
    }
    if !room.offboarded.is_empty() {
        doc["offboarded"] = json!(room.offboarded.iter().map(crate::offboard::Dropped::to_json).collect::<Vec<_>>());
    }
    if !room.unused_accounts.is_empty() {
        doc["accounts_seen"] = json!(room.unused_accounts);
    }
    if let Some(read) = &call.sources.hub_roof {
        doc["hub_roof"] = crate::hubroof::judge(read(), &modes.values().collect::<Vec<_>>(), s, now);
    }
    if let Some(uf) = usage_fold { doc["usage_fold"] = uf; }
    let fold = fleetd_seats::toolmix::fold(call.state_root, &tool_knobs, &names, &assistant, now);
    let fold_lines: Vec<Value> = fold["off_board"].as_array().map_or_else(Vec::new, |rows| rows.iter()
        .filter_map(|r| (r["seat"].as_str().zip(r["words"].as_str())).map(|(seat, w)| (seat.to_owned(), w.to_owned())))
        .map(|(seat, w)| json!(format!("  seat tools, counted but not listed here: {seat} {w}"))).collect());
    if !fold_lines.is_empty() {
        let mut o = fold.as_object().cloned().unwrap_or_default();
        o.insert("lines".into(), json!(fold_lines));
        doc["seat_tools_fold"] = Value::Object(o);
    }
    // Present only when a RED or lapsed seat word names a seat the board does not show: a board with none answers as before.
    if !exemptions_elsewhere.is_empty() {
        doc["exemptions_elsewhere"] = json!(exemptions_elsewhere);
    }
    // Present only when a dated word naming no seat ends soon or lapsed lately: a board with none answers as before.
    if !dated_words.is_empty() {
        doc["dated_words"] = json!(dated_words);
    }
    // Item (5): surface any malformed standing Door B words on the board even when capacity.door_b.mode is "off".
    let bad_door_b = crate::doorb::bad_setting_words(s);
    if !bad_door_b.is_empty() {
        doc["door_b_unread_words"] = json!(bad_door_b);
    }
    if !tier_words.is_empty() {
        let min_pct = s.number(fleetd_tasks::brief::MIN_PCT_KEY)
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| (n as u64).min(100))
            .unwrap_or(fleetd_tasks::brief::DEFAULT_MIN_PCT);
        let lands_res = call.sources.lands.as_ref().map(|f| f());
        let mut summary = match &lands_res {
            Some(Ok(outcomes)) => fleetd_tasks::brief::daily_summary(call.state_root, now, min_pct, Some(outcomes)),
            Some(Err(why)) => {
                let mut sum = fleetd_tasks::brief::daily_summary(call.state_root, now, min_pct, None);
                sum.unread = Some(why.clone());
                sum
            }
            None => fleetd_tasks::brief::daily_summary(call.state_root, now, min_pct, None),
        };
        if summary.begun > 0 || summary.unread.is_some() {
            if let Ok(v) = serde_json::to_value(&summary) {
                doc["tier_briefs"] = v;
            }
        } else {
            summary.unread = None;
            if let Ok(v) = serde_json::to_value(&summary) {
                doc["tier_briefs"] = v;
            }
        }
    }
    let startable_slice = open.is_ok().then_some(startable_rows.as_slice());
    if let Some(door_b) = crate::doorb::board_shadow_summary(call.state_root, inputs, Some(&room), Some(&ceilings), &seat_taken, Some(&living_seats), startable_slice, now, s) {
        doc["door_b"] = door_b;
    }
    if want.is_none() && !all {
        crate::usagefold::publish_seat_facts(call.state_root, &doc, now, s, &|name| seat_models.get(name).cloned(), call.sources.accounts.as_ref());
    }
    Ok(doc)
}

/// A seat's door as the board prints it: the cap, the family share it binds to, its qualification and width evidence.
type Door = (crate::capacity::Cap, Option<Value>, Value, Value);

fn door_of(inputs: &Inputs, name: &str) -> Door {
    match inputs.door(name) {
        Ok(door) => {
            let share = inputs.cap_share(name, &door).map(|sh| json!({"source": sh.source, "override": sh.override_by, "binds": sh.binds}));
            (door.cap(), share, door.evidence["qualification"].clone(), door.evidence["width_evidence"].clone())
        }
        Err(raised) => (crate::capacity::Cap { limit: Limit::Unknown, source: raised.text }, None, Value::Null, Value::Null),
    }
}

/// The `(step_from, step_at)` anchor for a follower seat: keep an active step-down hold only while inside one dwell
/// and the last published share is strictly between 0 and `from` (neither wiped by a wall nor risen past `from`).
fn step_anchor(had: i64, prev: Option<(i64, f64)>, dwell: f64, now: f64) -> (i64, f64) {
    match prev {
        Some((from, at)) if now - at < dwell && had > 0 && had < from => (from, at),
        _ => (had, now),
    }
}

/// Persist `(step_from, step_at)` onto `seat-facts.json` only when this pass actually cut the seat to a positive share
/// (`0 < cap < from`), clamped to `cap + step` so a budget-bounded drop cannot bounce back up if lanes rise inside the
/// dwell. A wall (`cap == 0`) or a non-cut (`cap >= from`) clears any stale hold.
fn persist_step(cap: Option<i64>, anchor: (i64, f64), step: Option<i64>) -> Option<(i64, f64)> {
    let (from, at) = anchor;
    let c = cap.filter(|&c| c > 0 && c < from)?;
    let clamped = step.map_or(from, |s| from.min(c.saturating_add(s)));
    Some((clamped, at))
}

fn no_proxy(seat: &crate::capacity::Seat) -> Result<Option<String>, String> {
    let Some(rec) = seat.record.as_ref() else { return Ok(None) };
    let Some(harness) = rec["harness"].as_str().filter(|h| !h.is_empty()) else { return Ok(None) };
    if harness == "claude-proxy" || rec["proxy_dir"].as_str().is_some_and(|d| !d.is_empty()) { return Ok(None); }
    if let Some(dir) = rec["directory"].as_str().filter(|d| !d.is_empty()) {
        let cfg = std::path::Path::new(dir).join("config.yaml");
        match fleetd_infra::fs::open_no_follow(&cfg, std::fs::OpenOptions::new().read(true), true) {
            Ok(file) => match file.metadata() {
                Ok(meta) if meta.is_file() => return Ok(None),
                Ok(_) => return Err(format!("{} is not a regular file", cfg.display())),
                Err(e) => return Err(format!("{} does not read: {e}", cfg.display())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} does not read: {e}", cfg.display())),
        }
    }
    Ok(Some(format!("seat {} runs harness {harness}: it has no proxy", seat.name)))
}

fn family_rows(call: &Verb, inputs: &Inputs, s: &Settings, groups: &Map<String, Value>, rooms: Option<&[crate::pools::Pool]>,
               pace: Option<&Value>) -> Vec<Value> {
    use crate::familyboard::{self, SeatFact};
    let fams = inputs.fams();
    let seats: Vec<String> = fams.values().filter(|f| f.state == State::Active).flat_map(|f| f.shares.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    let register = inputs.register.as_ref().ok();
    let records: Vec<(String, Option<&Value>)> = seats.iter()
        .map(|seat| (seat.clone(), register.and_then(|r| r.get(seat)).and_then(|x| x.record.as_ref()))).collect();
    let mut last = crate::proxy429::last_answers(call.state_root, s, &records, call.now);
    let mut facts: BTreeMap<String, SeatFact> = groups.values().flat_map(|g| g["seats"].as_array().into_iter().flatten())
        .filter_map(|r| Some((r["seat"].as_str()?.to_owned(), r)))
        .map(|(seat, r)| {
            let fact = SeatFact { project: r["project"].as_str().map(str::to_owned), running: r["running"].as_i64(),
                                  held: r["held_rows"].as_i64(), cap: Some((r["cap"].clone(), r["cap_source"].as_str().map(str::to_owned))),
                                  last: last.remove(&seat), ..SeatFact::default() };
            (seat, fact)
        }).collect();
    for seat in seats {
        facts.entry(seat.clone()).or_insert_with(|| SeatFact { last: last.remove(&seat), ..SeatFact::default() });
    }
    let models = pace.map_or_else(|| Err("the plan-pace reading is not held on this path".to_owned()), familyboard::model_families);
    familyboard::rows(&familyboard::Board { inputs, fams: &fams, facts: &facts, rooms, models: &models, settings: s })
}

fn go_usage(root: &std::path::Path, s: &Settings, now: f64, go_slot: Option<&crate::goallowance::FoldSlot>) -> Value {
    let (rec, _why) = crate::golimits::read(root, s, now);
    let months = crate::golimits::monthly_limits(rec.as_ref(), crate::goallowance::PLAN);
    let mut local = None;
    let fold = |slot: &mut Option<(fleetd_infra::ledger_resume::LedgerCursor, crate::goallowance::AllowanceFold)>| {
        crate::goallowance::read_board(root, s, now, &months, slot)
    };
    let (folded, why, census) = match go_slot {
        Some(held) => fold(&mut held.lock().unwrap_or_else(|e| e.into_inner())),
        None => fold(&mut local),
    };
    go_usage_json(folded, why, &census)
}

/// The board's `go_usage` JSON: `[{key: {model: windows}} | null, why, {seat: [with, without]}]`.
pub(crate) fn go_usage_json(folded: Option<crate::goallowance::Folded>, why: Option<String>, census: &crate::goallowance::Census) -> Value {
    let keys = folded.map(|folded| {
        let mut keys = serde_json::Map::new();
        for (key, models) in folded {
            let mut ms = serde_json::Map::new();
            for (model, wins) in models {
                ms.insert(model, crate::goallowance::windows_json(&wins));
            }
            keys.insert(key, Value::Object(ms));
        }
        Value::Object(keys)
    });
    json!([keys, why, census])
}

pub fn cap_provenance(row: &Value) -> String {
    let (q, width, basis) = (&row["qualification"], &row["width_evidence"], row["qualification"]["basis"].as_str());
    let shared = row["cap_share"].as_object().filter(|s| {
        s.get("binds") == Some(&Value::Bool(true)) || !matches!(basis, Some("plan" | "mode" | "measured reading"))
    });
    let floor = if let Some(s) = shared {
        let mut f = s.get("source").and_then(Value::as_str).unwrap_or_default().to_owned();
        if let Some(who) = s.get("override").and_then(Value::as_str).filter(|w| !w.is_empty()) { f.push_str(&format!(" (override={who})")); }
        if s.get("binds") == Some(&Value::Bool(true)) { f.push_str(", which caps the seat's own word"); }
        f
    } else {
        match basis {
            Some("plan") => format!("declared width {} in settings ({}), set {}", n(&q["count"]), py_or(&q["source"], "no source"), py_or(&q["at"], "UNKNOWN")),
            Some("mode") => format!("family mode {} (pool {})", py_or(&q["mode"], "UNKNOWN"), py_or(&q["pool_id"], "UNKNOWN")),
            Some("measured reading") => format!("measured reading ({}), measured {}", py_or(&q["source"], "no source"), py_or(&q["at"], "UNKNOWN")),
            _ => "default (no declaration, no measured reading)".to_owned(),
        }
    };
    let grew = if shared.is_some() {
        "not grown: the family share sets it, not the seat's own refusals".to_owned()
    } else if width["state"] == "measured" {
        format!("grown to {} from this seat's own refusals: {} 429s / {} requests over {}s, measured {}",
            n(&row["subagent_cap"]), n(&width["errors"]), n(&width["calls"]), n(&width["window_s"]), py_or(&width["measured_at"], "UNKNOWN"))
    } else {
        "not grown (no measured refusal reading)".to_owned()
    };
    format!("from {floor}; {grew}")
}

/// The shown pools the board folds into one line (each with why), `capacity.board.fold_unread_s` (0: none): a pool
/// that does not read (no level) and either its newest reading is older than the bound or every seat that draws it
/// is retired, archived or proven gone. THE CLASS: the pools of accounts the owner retired (Morph, Z.ai, OpenCode
/// Go, ocgo-*) printed a pool row and an UNKNOWN mode row each, their stated readings 112 to 504 hours old, eight
/// of the board's fourteen mode lines, drowning the live ones. A homed pool stays a room (its project's UNKNOWN),
/// and a pool that reads is never folded however old.
fn fold_unread<'a>(shown: &[&'a crate::pools::Pool], register: Option<&BTreeMap<String, crate::capacity::Seat>>,
                   gone: &std::collections::BTreeSet<String>, s: &Settings, now: f64) -> Vec<(&'a crate::pools::Pool, String)> {
    let Some(most) = s.number("capacity.board.fold_unread_s").filter(|n| *n > 0.0) else { return Vec::new() };
    shown.iter().copied().filter(|p| !p.homed && (p.remaining_pct.is_none() || !p.quota_known)).filter_map(|p| {
        let age = p.age_s.or_else(|| p.room.get("age_s").and_then(Value::as_f64))
            .or_else(|| p.room.get("read_at").and_then(Value::as_f64).map(|t| now - t));
        if let Some(age) = age.filter(|a| *a > most) {
            return Some((p, format!("unread, newest reading {} old", crate::pools::span(age))));
        }
        let family = family_word(p.provider.as_deref().unwrap_or(&p.family), s);
        let mut seats: Vec<(&str, bool)> = register.into_iter().flat_map(|r| r.values())
            .filter(|x| x.family.as_deref().is_ok_and(|f| family_word(f, s) == family) || x.name == p.family)
            .map(|x| (x.name.as_str(), x.gone.is_some() || gone.contains(&x.name))).collect();
        for d in p.room.get("drawn_by").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if !seats.iter().any(|(n, _)| *n == d) {
                let retired = register.and_then(|r| r.get(d)).is_some_and(|x| x.gone.is_some()) || gone.contains(d);
                seats.push((d, retired));
            }
        }
        (!seats.is_empty() && seats.iter().all(|(_, r)| *r)).then(|| {
            let names: Vec<&str> = seats.iter().map(|(n, _)| *n).collect();
            (p, format!("unread, every seat that draws it retired or gone ({})", names.join(", ")))
        })
    }).collect()
}

/// The one line the folded pools print as (none when nothing folds).
fn folded_line(folded: &[(&crate::pools::Pool, String)], modes: usize, s: &Settings) -> Option<String> {
    if folded.is_empty() {
        return None;
    }
    let most = s.number("capacity.board.fold_unread_s").unwrap_or_default();
    let said: Vec<String> = folded.iter().map(|(p, why)| format!("{} ({why})", p.name)).collect();
    let modes = if modes == 0 { String::new() } else { format!(", with their {modes} UNKNOWN mode line{}", if modes == 1 { "" } else { "s" }) };
    Some(format!("  retired/stale pools: {} folded{modes} (unread past capacity.board.fold_unread_s {}s or every seat retired; \
--all shows each): {}", folded.len(), most as i64, said.join("; ")))
}

pub(crate) fn shown(p: &crate::pools::Pool) -> bool {
    p.scope.as_deref() == Some(SHARED) || p.state != "UNKNOWN" || p.homed || p.room.get("quota_group").is_some_and(|g| !g.is_null())
}

/// A row's project label: its own `project` field, else `UNPLACED` when it names none.
fn project_label(row: &Map<String, Value>) -> &str {
    row.get("project")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .unwrap_or(UNPLACED)
}

/// Per-board project-id canonicalizer: maps aliases, retired successors, checkout paths/worktrees, and unique
/// checkout directory basenames to canonical registry project id via `registry.json`, falling back to the raw label
/// when no registry entry claims it. Also caches the seat rename lineage once per pass.
struct ProjectResolver<'a> {
    root: &'a std::path::Path,
    cache: BTreeMap<String, Option<String>>,
    seat_aliases: Option<Arc<BTreeMap<String, String>>>,
    brief_cache: fleetd_tasks::brief::PassCache,
}

impl<'a> ProjectResolver<'a> {
    fn new(root: &'a std::path::Path) -> Self {
        Self { root, cache: BTreeMap::new(), seat_aliases: None, brief_cache: fleetd_tasks::brief::PassCache::default() }
    }

    fn seat_aliases(&mut self) -> Arc<BTreeMap<String, String>> {
        Arc::clone(self.seat_aliases.get_or_insert_with(|| fleetd_seats::record::current_names(self.root)))
    }

    fn resolve(&mut self, label: &str) -> Option<String> {
        if let Some(found) = self.cache.get(label) {
            return found.clone();
        }
        let found = fleetd_tasks::custodyserve::project_key(self.root, Some(label));
        self.cache.insert(label.to_owned(), found.clone());
        found
    }

    fn canonical(&mut self, label: &str) -> String {
        self.resolve(label).unwrap_or_else(|| label.to_owned())
    }

    fn place(&mut self, seat: &crate::capacity::Seat, memos: &[&reading::Memo]) -> String {
        let memo_proj = memos.iter().find(|m| m.name.eq_ignore_ascii_case(&seat.name)).and_then(|m| m.project.as_deref());
        let worktree = seat.record.as_ref().and_then(|r| r.get("worktree").and_then(Value::as_str)).filter(|w| !w.is_empty());
        if let Some(raw) = memo_proj {
            return self.resolve(raw).or_else(|| worktree.and_then(|w| self.resolve(w))).unwrap_or_else(|| raw.to_owned());
        }
        if let Some(raw) = seat.project.as_deref() {
            return self.resolve(raw).or_else(|| worktree.and_then(|w| self.resolve(w))).unwrap_or_else(|| raw.to_owned());
        }
        worktree.and_then(|w| self.resolve(w)).unwrap_or_else(|| UNPLACED.into())
    }
}

fn klass(family: Option<&str>, lanes: Option<u64>, unread: bool, inputs: &Inputs, modes: &BTreeMap<String, modes::Mode>,
         s: &Settings) -> Value {
    if unread {
        return Value::Null;
    }
    let family = family.map(|f| family_word(f, s));
    let budgeted = family.as_ref().is_some_and(|f| inputs.budgets.values().any(|b| family_word(&b.family, s) == *f));
    let pool = if budgeted || family.as_ref().is_some_and(|f| modes.contains_key(f)) { "variable" } else { "fixed 24/7" };
    match lanes {
        Some(n) if n <= 1 => json!("1-lane"),
        None if !budgeted => Value::Null,
        _ => json!(pool),
    }
}

pub(crate) fn open_status(row: &Map<String, Value>, statuses: &[String]) -> bool {
    fleetd_tasks::record::status_word(row).is_some_and(|st| statuses.iter().any(|w| w == st))
}

pub struct Thresholds {
    pub own: Option<i64>,
    pub margin: Option<i64>,
    pub idle: Option<i64>,
    pub need: Option<i64>,
    pub uncapped_width: Option<i64>,
}

pub fn thresholds(s: &Settings) -> Thresholds {
    let int = |k: &str| s.number(k).filter(|n| n.fract() == 0.0).map(|n| n as i64);
    Thresholds {
        own: int("capacity.seat_own_rows"),
        margin: int("capacity.overload_margin"),
        idle: int("capacity.idle_lanes_min"),
        need: int("capacity.needs_work_min"),
        uncapped_width: int("subagent_cap.declared_uncapped_width"),
    }
}

/// Whether `capacity.burst_seats` (`FAMILY/ROLE` words) names a seat of this family and role: its helper places are a limit it
/// bursts into, never a number it owes. No line then counts them as idle; what its work needs is the seat's own judgment.
pub fn bursts(family: Option<&str>, role: Option<&str>, s: &Settings) -> bool {
    let (Some(family), Some(role)) = (family, role.map(str::trim)) else { return false };
    let family = crate::modes::family_word(family, s);
    s.words("capacity.burst_seats").iter().filter_map(|w| w.split_once('/'))
        .any(|(f, r)| crate::modes::family_word(f.trim(), s) == family && r.trim().eq_ignore_ascii_case(role))
}

/// The thresholds of a seat that owes no helper ([`bursts`]): no count of waiting rows makes its free places IDLE LANES.
pub fn burst_thresholds(s: &Settings) -> Thresholds {
    Thresholds { idle: Some(i64::MAX), ..thresholds(s) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadPosture {
    pub offers: bool,
    pub hand_off: bool,
}

impl LoadPosture {
    /// The posture of a seat whose traits did not resolve: what every seat read before `hand_off` existed.
    pub fn open() -> LoadPosture {
        LoadPosture { offers: true, hand_off: true }
    }
}

impl Default for LoadPosture {
    fn default() -> LoadPosture { LoadPosture::open() }
}

/// The posture one resolved [`fleetd_infra::role_traits::Traits`] gives the board's load words.
pub fn posture_of(t: &fleetd_infra::role_traits::Traits) -> LoadPosture {
    LoadPosture {
        offers: t.on(fleetd_infra::role_traits::OFFERS),
        hand_off: t.on(fleetd_infra::role_traits::HAND_OFF),
    }
}

/// [`posture_of`] over the `seats.role_traits` `rows` for `seat` of recorded `role`.
pub fn load_posture(rows: &[String], seat: &str, role: Option<&str>) -> LoadPosture {
    posture_of(&fleetd_infra::role_traits::Traits::new(rows, seat, role))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsedAs {
    Advisor,
    Builder,
    None,
}

impl UsedAs {
    /// The word the memo and the board's line carry, and the one the landing door reads.
    pub fn word(self) -> &'static str {
        match self {
            UsedAs::Advisor => "advisor",
            UsedAs::Builder => "builder",
            UsedAs::None => "none",
        }
    }
}

/// [`UsedAs`] with the words that decided it. Both ride the memo and the board's line; the door reads the word alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Strength {
    pub used_as: UsedAs,
    pub why: String,
}

/// What [`used_as_of`] reads, gathered once by the writer: no setting, file or clock is read inside the function.
#[derive(Clone, Debug, Default)]
pub struct StrengthFacts {
    /// `Inputs::credit_gate` said this seat may start no row: the gate is shut, its pool is walled, empty or reserved,
    /// or its meter did not read. An unread meter is never room.
    pub credit_shut: bool,
    /// Its seat or family is a key of `capacity.api_credit_budgets` whose account is not draining: a dollar balance
    /// stands behind it.
    pub prepaid: bool,
    /// The seat is on "answers only": it may answer asks and has no building places. That is one thing, and having
    /// places another.
    pub answers_only: bool,
    /// Its family and mode stand in `bones.idleseat.advisory_modes`: an order keeps it advisory.
    pub advisory_mode: bool,
    /// The seat is on a whole rest (a parked rest, not "answers only").
    pub rested: bool,
    /// `tasks.tier_briefs` words: a family named under `none=` is named for no brief.
    pub tier_briefs: Vec<String>,
}

/// `None` first: a seat whose credit gate is shut, or that is on a whole rest, takes no work and is no reader. Then
/// `Advisor`: a family named under `none=` in `tasks.tier_briefs` AND (prepaid, or on "answers only", or standing
/// advisory by order). Everything else is `Builder`, and an unknown family is `Builder` with why "strength not named",
/// never `Advisor`.
pub fn used_as_of(family: Option<&str>, f: &StrengthFacts) -> Strength {
    if f.credit_shut {
        return Strength { used_as: UsedAs::None, why: "credit shut: the gate says it may start no row".into() };
    }
    if f.rested {
        return Strength { used_as: UsedAs::None, why: "a whole rest".into() };
    }
    let Some(fam) = family.map(str::trim).filter(|f| !f.is_empty() && !f.eq_ignore_ascii_case("unknown")) else {
        return Strength { used_as: UsedAs::Builder, why: "strength not named".into() };
    };
    let named_for_no_brief = fleetd_tasks::brief::policy_for_family(Some(fam), &f.tier_briefs) == fleetd_tasks::brief::Policy::None;
    if named_for_no_brief && (f.prepaid || f.answers_only || f.advisory_mode) {
        let why = if f.prepaid {
            "prepaid credit, named for no brief".to_owned()
        } else if f.answers_only {
            "answers only, named for no brief".to_owned()
        } else {
            "advisory by order, named for no brief".to_owned()
        };
        return Strength { used_as: UsedAs::Advisor, why };
    }
    Strength { used_as: UsedAs::Builder, why: format!("strength {fam}: builds") }
}

pub fn load_verdict(running: Option<i64>, available: Option<i64>, held: Option<i64>, th: &Thresholds, uncapped: bool,
                    effective: Option<i64>, posture: LoadPosture) -> (String, String, Option<i64>) {
    load_verdict_ready(running, available, held, th, uncapped, effective, None, posture)
}

/// The held rows `seat` could start now, over the open rows the board already read: owned, in the seat's project, in a ready status (`capacity.width_ready_statuses`), with no open close proposal waiting on the lead and nothing `row_reason` names (another's claim, a dispatch, a lane, a blocker).
#[cfg(test)]
fn startable_rows(rows: &[Value], seat: &str, seat_project: &str, resolver: &mut ProjectResolver<'_>, ready_statuses: &[String], finished: &fleetd_tasks::finished::Finished) -> i64 {
    startable_rows_for(rows, seat, seat_project, None, None, resolver, ready_statuses, &Settings::empty(), 0.0, finished)
}

#[allow(clippy::too_many_arguments)]
fn startable_rows_for(
    rows: &[Value],
    seat: &str,
    seat_project: &str,
    seat_family: Option<&str>,
    seat_record: Option<&Value>,
    resolver: &mut ProjectResolver<'_>,
    ready_statuses: &[String],
    s: &Settings,
    now: f64,
    finished: &fleetd_tasks::finished::Finished,
) -> i64 {
    startable_mask(rows, seat, seat_project, seat_family, seat_record, resolver, ready_statuses, s, now, finished).into_iter().filter(|ok| *ok).count() as i64
}

pub(crate) struct StartablePass<'a> {
    resolver: ProjectResolver<'a>,
    finished: fleetd_tasks::finished::Finished,
}

impl<'a> StartablePass<'a> {
    pub(crate) fn new(root: &'a std::path::Path, finished: fleetd_tasks::finished::Finished) -> Self {
        Self { resolver: ProjectResolver::new(root), finished }
    }

    pub(crate) fn resolve(&mut self, label: &str) -> Option<String> {
        self.resolver.resolve(label)
    }

    pub(crate) fn canonical(&mut self, label: &str) -> String {
        self.resolver.canonical(label)
    }

    pub(crate) fn seat_aliases(&mut self) -> Arc<BTreeMap<String, String>> {
        self.resolver.seat_aliases()
    }

    /// Whether `seat` of `seat_family` may begin `row` now, in its own project: the one answer the board's count, lane-fill and
    /// the hand line read (no row clone).
    pub(crate) fn may_begin(&mut self, row: &Map<String, Value>, seat: &str, seat_project: &str, seat_family: Option<&str>,
                            s: &Settings, now: f64) -> bool {
        owns_ready(row, seat, &s.words("capacity.width_ready_statuses"))
            && self.resolver.canonical(project_label(row)) == seat_project
            && clear_to_begin(row, seat, seat_project, seat_family, &mut self.resolver, &self.finished, s, now)
    }

    pub(crate) fn is_finished_map(&self, row: &Map<String, Value>) -> bool {
        self.finished.row(row)
    }
}

/// Which of `rows` `seat` could start now, in their order, for a caller that hands them out (lane-fill): the board's own
/// count, over the held reading's project, memos and settings. Err names what did not read.
pub fn startable(held: &crate::resident::Held, root: &std::path::Path, seat: &str, rows: &[Value], finished: &fleetd_tasks::finished::Finished) -> Result<Vec<bool>, String> {
    let settings = held.inputs.settings.as_ref().map_err(|why| format!("settings unread: {why}"))?;
    let register = held.inputs.register.as_ref().map_err(|why| format!("the register did not read: {why}"))?;
    let own = register.get(seat).ok_or_else(|| format!("the register names no {seat}"))?;
    let memos: Vec<&reading::Memo> = held.room.memos.as_ref().map_or_else(|_| Vec::new(), |m| m.iter().collect());
    let mut resolver = ProjectResolver::new(root);
    resolver.brief_cache.seed_families(
        register.iter().filter_map(|(name, s)| s.family.as_deref().ok().map(|f| (name.as_str(), f))),
    );
    resolver.brief_cache.seed_families(
        memos.iter().filter_map(|m| m.family.as_deref().map(|f| (m.name.as_str(), f))),
    );
    let project = resolver.place(own, &memos);
    let memo_fam = memos.iter().find(|m| m.name.eq_ignore_ascii_case(seat)).and_then(|m| m.family.as_deref());
    let family = memo_fam.or_else(|| own.family.as_deref().ok());
    Ok(startable_mask(rows, seat, &project, family, own.record.as_ref(), &mut resolver, &settings.words("capacity.width_ready_statuses"), settings, unix_now(), finished))
}

fn owns_ready(row: &Map<String, Value>, seat: &str, ready_statuses: &[String]) -> bool {
    row.get("owner").and_then(Value::as_str).is_some_and(|o| o.eq_ignore_ascii_case(seat))
        && fleetd_tasks::record::work_status(row).is_some_and(|st| ready_statuses.iter().any(|w| w == st))
}

#[allow(clippy::too_many_arguments)]
fn clear_to_begin(row: &Map<String, Value>, seat: &str, seat_project: &str, seat_family: Option<&str>,
                  resolver: &mut ProjectResolver<'_>, finished: &fleetd_tasks::finished::Finished, s: &Settings, now: f64) -> bool {
    let seat_aliases = resolver.seat_aliases();
    !finished.row(row)
        && !finished.held(row)
        && crate::width::Holds::new(resolver.root, seat_project, seat_aliases, s, now).reason("", row, seat).is_none()
        && !brief_blocks(row, seat_family, s, now, resolver, finished)
}

fn brief_blocks(row: &Map<String, Value>, seat_family: Option<&str>, s: &Settings, now: f64, resolver: &mut ProjectResolver<'_>,
                finished: &fleetd_tasks::finished::Finished) -> bool {
    if row.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
        return false;
    }
    let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
    if fleetd_tasks::brief::policy_for_family(seat_family, &tier_words) != fleetd_tasks::brief::Policy::Brief {
        return false;
    }
    let grace_h = s.number(fleetd_tasks::brief::GRACE_H_KEY).unwrap_or(fleetd_tasks::brief::DEFAULT_GRACE_H);
    fleetd_tasks::brief::gate_row_cached(resolver.root, row, seat_family, &tier_words, grace_h, now, finished, &mut resolver.brief_cache)
        .1
        .blocks_start()
}

#[allow(clippy::too_many_arguments)]
fn startable_mask(
    rows: &[Value],
    seat: &str,
    seat_project: &str,
    seat_family: Option<&str>,
    seat_record: Option<&Value>,
    resolver: &mut ProjectResolver<'_>,
    ready_statuses: &[String],
    s: &Settings,
    now: f64,
    finished: &fleetd_tasks::finished::Finished,
) -> Vec<bool> {
    let lend_rules = crate::lend::parse_rules(resolver.root, s);
    let can_lend = !lend_rules.is_empty()
        && crate::lend::is_lender_seat(seat, s)
        && seat_record.and_then(fleetd_seats::record::chats_to_training_why).is_none();
    rows.iter()
        .map(|r| {
            let Some(row) = r.as_object() else { return false };
            if !owns_ready(row, seat, ready_statuses) {
                return false;
            }
            let row_project = resolver.canonical(project_label(row));
            let project_ok = row_project == seat_project
                || (can_lend
                    && !row_project.is_empty()
                    && crate::lend::row_allows(r)
                    && !crate::lend::row_is_private(resolver.root, r, s)
                    && seat_family.is_some_and(|fam| crate::lend::limit_for(&lend_rules, &row_project, fam, s).is_some()));
            project_ok && clear_to_begin(row, seat, seat_project, seat_family, resolver, finished, s, now)
        })
        .collect()
}

/// The start count the board offers, and what its sentence adds: lane-fill's answer for a seat whose rows it starts
/// ([`starter_offer`](fleetd_tasks::resident::lanefill::starter_offer)), with how many of them wait for the agent; else
/// the board's own count, which also stands, and is said to, where the starter's did not read.
fn starter_ready(global: &std::path::Path, ready: ReadyRows, sample: &Value) -> (ReadyRows, String) {
    match fleetd_tasks::resident::lanefill::starter_offer(global, sample) {
        None => (ready, String::new()),
        Some(Ok((starts, waits))) => {
            let said = if waits > 0 { format!("; {waits} wait for a close or a new step of the agent") } else { String::new() };
            (ready.map(|_| starts as i64), said)
        }
        Some(Err(why)) => (ready, format!("; lane-fill's own count did not read ({why})")),
    }
}

/// The words for a start offer of zero: what the raw custody count was made of, so the reader sees why nothing starts.
fn capped_why(ready: ReadyRows, held: i64, running: i64) -> String {
    match ready {
        Some(n) => format!("{n} of the {held} held rows are eligible to start (owned, same project, ready, unblocked), {running} run now"),
        None => "startable rows were not counted".to_owned(),
    }
}

/// The eligible rows a seat could actually start, when the caller counted them: owned, same project, in a ready status, with no blocker and no open close proposal waiting on the lead (`width.rs` counts the same rows).
pub type ReadyRows = Option<i64>;

/// What holds a resting seat's places, and until when, from its rest record.
fn rest_hold(rest: &fleetd_seats::wake::rest::RestRecord) -> (&'static str, Option<f64>) {
    let why = if rest.kind.as_deref() == Some("wall") { "empty" } else if fleetd_seats::wake::rest::answers_only(rest) && !fleetd_seats::wake::rest::any_word(rest) { "past-pace" } else { "rest" };
    (why, rest.until)
}

/// Why a seat does not use its free helper places, as facts for a reader that draws words (the console's Agents page): the
/// verdict's own numbers (`row`'s `load` and [`free_of`](crate::ceilings::free_of)), never a judgement beside them.
/// `parked` of its `running` helpers only wait for a machine and take no place; `free` places it may fill now; `tasks` that wait with no helper and how many of them could `start`; `idle`, whether the
/// verdict asks it for more helpers; `held`, the places of its limit it may not fill now, with why. `{unread}` names what
/// did not read. None: no place of its limit is free, or it has no limit.
fn free_places(row: &Value, ceiling: &crate::ceilings::Ceiling, parked_x: f64, ready: ReadyRows, own: Option<i64>, hold: Option<(&str, Option<f64>)>) -> Option<Value> {
    let limit = row["cap"].as_i64()?;
    let (running, parked) = (row["running"].as_i64(), row["parked"].as_i64());
    let Some(run) = running else { return Some(json!({"unread": "its helpers"})) };
    let of_limit = crate::ceilings::free_of(Some(limit), running, parked, parked_x).filter(|n| *n > 0)?;
    let held = |places: i64, why: &str, until: Option<f64>, most: Option<i64>| json!({"places": places, "why": why, "until": until, "most": most});
    let parked = parked.unwrap_or(0);
    if let Some((why, until)) = hold {
        return Some(json!({"running": run, "parked": parked, "free": 0, "held": held(of_limit, why, until, None)}));
    }
    let Some(free) = row["available"].as_i64().map(|n| n.min(of_limit)) else { return Some(json!({"unread": "the pace of its account"})) };
    let why = match ceiling.mode.as_deref() { Some("WALLED") => "walled", Some("EMPTY") => "empty", Some("RESERVED") => "reserve", Some(_) => "pace", None => "speed" };
    let held = (free < of_limit).then(|| held(of_limit - free, why, ceiling.until, ceiling.cap));
    let (Some(rows), Some(own), Some(ready)) = (row["held_rows"].as_i64(), own, ready) else { return Some(json!({"unread": "its tasks"})) };
    let tasks = (rows - own - run).max(0);
    Some(json!({"running": run, "parked": parked, "free": free, "tasks": tasks, "start": ready.clamp(0, tasks), "idle": row["load"] == "IDLE LANES", "held": held}))
}

struct RowLoad {
    running: i64,
    available: i64,
    held: i64,
    own: i64,
    idle: i64,
    need: i64,
    can_run: i64,
    /// The waiting rows that could start now, and the rest of those nobody works; None where the startable rows were not
    /// counted.
    could: Option<i64>,
    rest: i64,
    handoff: i64,
    inferred_width: Option<i64>,
}

fn row_load(running: Option<i64>, available: Option<i64>, held: Option<i64>, ready: ReadyRows, th: &Thresholds,
            uncapped: bool) -> Result<RowLoad, String> {
    let inferred_width = th.uncapped_width.filter(|w| uncapped && available.is_none() && *w > 0);
    let available = available.or_else(|| Some((inferred_width? - running?).max(0)));
    let (Some(running), Some(available), Some(held), Some(own), Some(margin), Some(idle), Some(need)) =
        (running, available, held, th.own, th.margin, th.idle, th.need)
    else {
        let missing: Vec<&str> = [("running", running.is_none()), ("AVAILABLE", available.is_none()), ("held rows", held.is_none())]
            .iter().filter(|(_, m)| *m).map(|(n, _)| *n).collect();
        return Err(if missing.is_empty() { "load thresholds".to_owned() } else { missing.join(", ") });
    };
    let can_run = running + available + own;
    let could = ready.map(|r| r.min(held - own - running).max(0));
    let rest = ready.map_or(0, |r| (held - running - r.max(0)).max(0));
    let handoff = match could {
        Some(could) => (could - available - margin).max(0),
        None => Some(held.saturating_sub(can_run)).filter(|excess| *excess > margin).map_or(0, |excess| excess.max(0)),
    };
    Ok(RowLoad { running, available, held, own, idle, need, can_run, could, rest, handoff, inferred_width })
}

/// Rows to hand off, even when a start recommendation takes the headline: the startable ones past the free places and the margin, or raw custody where `ready` is uncounted.
pub(crate) fn handoff_rows(running: Option<i64>, available: Option<i64>, held: Option<i64>, ready: ReadyRows, th: &Thresholds,
                           uncapped: bool, posture: LoadPosture) -> i64 {
    if !posture.hand_off {
        return 0;
    }
    row_load(running, available, held, ready, th, uncapped).map_or(0, |load| load.handoff)
}

/// [`load_verdict`] capped by what the seat can start: a waiting row that is BLOCKED, another project's, or waiting on a close is no reason to start a helper.
#[allow(clippy::too_many_arguments)] // the raw counts, the caps and the seat's load posture
pub fn load_verdict_ready(running: Option<i64>, available: Option<i64>, held: Option<i64>, th: &Thresholds, uncapped: bool,
                          effective: Option<i64>, ready: ReadyRows, posture: LoadPosture) -> (String, String, Option<i64>) {
    let RowLoad { running, available, held, own, idle, need, can_run, could, rest, handoff, inferred_width } =
        match row_load(running, available, held, ready, th, uncapped) {
            Ok(load) => load,
            Err(names) => return ("UNKNOWN".into(), format!("{names} unread"), None),
        };
    let basis = inferred_width.map(|w| format!(" (uncapped, judged at subagent_cap.declared_uncapped_width {w})")).unwrap_or_default();
    let (room, waiting) = (can_run - held, held - own - running);
    let more = (posture.offers && room >= need).then_some(room);
    let s = |n: i64| if n == 1 { "" } else { "s" };
    // What may be started: never more than the free lanes, the waiting rows, or the ready rows (when counted). The
    // waiting count stays raw in its words; only the start offer is capped, and the cap says why.
    let startable = ready.map(|r| r.max(0).min(available).min(waiting.max(0)));
    // Both numbers, where the startable rows were counted: what could start, and what only waits.
    let counted = could.map(|c| format!("holds {held} tasks: {running} at work, {c} could start now with {available} place{} free",
                                        s(available)));
    let others = match rest {
        0 => String::new(),
        n => format!(" (the other {n} wait{} for a date, an event or another task)", if n == 1 { "s" } else { "" }),
    };
    let uncounted = " (startable tasks were not counted)";
    if available > 0 && waiting >= idle {
        let tail = if handoff > 0 && posture.hand_off {
            match could {
                Some(c) => format!("; {c} could start now; hand off {handoff}"),
                None => format!("; hand off {handoff}{uncounted}"),
            }
        } else if more.is_some() { format!("; room for {room} more rows") } else { String::new() };
        let rows = if waiting != 1 { "rows wait" } else { "row waits" };
        match startable {
            Some(0) => return ("OK".into(), format!("{waiting} held {rows} with {available} subagent{} free, but none of them is startable ({}{basis}); start nothing{tail}",
                                                  s(available), capped_why(ready, held, running)), None),
            Some(n) => return ("IDLE LANES".into(), format!("{waiting} held {rows} with {available} subagent{} free; start {}{}{tail}{basis}", s(available),
                                                           n, if n < available.min(waiting.max(0)) { format!(" (capped by {n} startable rows)") } else { String::new() }), more),
            None => return ("IDLE LANES".into(), format!("{waiting} held {rows} with {available} subagent{} free; start {}{tail}{basis}", s(available),
                                                         available.min(waiting)), more),
        }
    }
    if handoff > 0 {
        let (held_said, unsaid) = match &counted {
            Some(said) => (said.clone(), ""),
            None => (format!("holds {held} rows, runs at most {can_run}"), uncounted),
        };
        let said = if posture.hand_off {
            format!("{held_said}; hand off {handoff}{others}{unsaid}{basis}")
        } else {
            format!("{held_said}; its rows wait, or its own helpers take them{others}{unsaid}{basis}")
        };
        return ("OVERLOADED".into(), said, None);
    }
    if let Some(said) = counted.filter(|_| room < 0) {
        return ("OK".into(), format!("{said}; nothing to hand off{others}{basis}"), None);
    }
    // Own rows cover work already held, not fresh demand at a zero ceiling. AVAILABLE
    // alone cannot distinguish a full seat from one still draining a now-zero allocation.
    if effective == Some(0) {
        return ("OK".into(), format!("holds {held}; measured ceiling 0, no more work"), None);
    }
    if (available > 0 || held < own) && more.is_some() {
        return ("NEEDS WORK".into(), format!("holds {held} of {} it could run; give it {room} more{basis}", held + room), Some(room));
    }
    if !posture.offers && (available > 0 || held < own) {
        return ("OK".into(), format!("holds {held} of {} it could run; it takes no offers — fleet asks it for nothing{basis}", held + room), None);
    }
    if available == 0 {
        return ("OK".into(), format!("lanes full; holds {held}, runs at most {can_run}{basis}"), None);
    }
    ("OK".into(), format!("holds {held}, runs at most {can_run}{basis}"), None)
}

/// What a seat hears in place of a free-lane verdict while its helpers mostly wait for a machine: at least
/// `capacity.finish_first_waiting` of them and that share of all. Its next piece of work is to end those waits; another helper
/// would add one. None: under the line, or no count of them.
pub fn finish_first(running: Option<i64>, waiting: Option<i64>, s: &Settings) -> Option<String> {
    let (running, waiting) = (running?, waiting?);
    let least = s.number("capacity.finish_first_waiting").filter(|n| *n >= 1.0)?;
    let share = s.number("capacity.finish_first_share")?;
    (waiting as f64 >= least && waiting as f64 >= share * running as f64).then(|| format!(
        "{waiting} of {running} helpers only wait for a machine: FINISH FIRST. Give their job ids to one helper that keeps them all \
         and end the rest; new work comes after that"
    ))
}

fn totals(rows: &[Value]) -> Value {
    let uncapped = rows.iter().filter(|r| r["authorized_uncapped"] == true).count();
    let mut out = Map::new();
    let mut coverage = Map::new();
    for (key, field) in [("running", "running"), ("authorized_cap", "cap"), ("effective_cap", "effective_cap"),
                         ("available", "available"), ("overcommitted", "overcommitted")] {
        let values: Vec<i64> = rows.iter().filter_map(|r| r[field].as_i64()).collect();
        let less = if key == "authorized_cap" { uncapped } else { 0 };
        coverage.insert(key.into(), json!({"measured": values.len(), "unknown": rows.len() - values.len() - less}));
        out.insert(key.into(), if values.is_empty() { Value::Null } else { json!(values.iter().sum::<i64>()) });
    }
    out.insert("coverage".into(), Value::Object(coverage));
    out.insert("unknown".into(), json!(rows.iter().filter(|r| r["available"].is_null()).count()));
    out.insert("authorized_uncapped".into(), json!(uncapped));
    Value::Object(out)
}

fn priorities(rows: &[&Value], totals: &Value, s: &Settings) -> Value {
    let ranks = s.words("capacity.priority_ranks");
    let Some(first) = ranks.first() else { return Value::Null };
    let asked = |r: &Value| r["origin"] == "owner";
    let prio = |r: &Value| py_or(&r["priority"], "");
    let mut picked: Vec<&Value> = rows.iter().copied().filter(|r| asked(r) || ranks.contains(&prio(r))).collect();
    picked.sort_by_key(|r| (!asked(r), ranks.iter().position(|p| *p == prio(r)).unwrap_or(ranks.len()), py(&r["id"])));
    let budget = totals["effective_cap"].as_i64();
    let (mut shown, mut more) = (Vec::new(), BTreeMap::<String, i64>::new());
    for r in picked {
        let p = Some(prio(r)).filter(|p| !p.is_empty()).unwrap_or_else(|| "unprioritized".into());
        if asked(r) || p == *first || budget.is_some_and(|b| (shown.len() as i64) < b) {
            shown.push(json!({"id": py(&r["id"]), "priority": p, "title": py_or(&r["title"], "?"), "owner": r["owner"],
                              "asked": asked(r)}));
        } else {
            *more.entry(p).or_default() += 1;
        }
    }
    json!({"budget": budget, "rows": shown, "more": more, "ranks": ranks})
}

/// Python's `str()` of a JSON value.
fn py(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// Python's `str(v or default)`.
fn py_or(v: &Value, default: &str) -> String {
    match v {
        Value::Null | Value::Bool(false) => default.into(),
        Value::String(s) if s.is_empty() => default.into(),
        other => py(other),
    }
}

fn n(v: &Value) -> String {
    if v.is_null() { "UNKNOWN".into() } else { py(v) }
}

fn title(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars { text.into() } else { text.chars().take(chars.saturating_sub(1)).collect::<String>() + "…" }
}

pub(crate) fn seat_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= SEAT_COL {
        return name.into();
    }
    let tail = (SEAT_COL - 1) / 2 + 1;
    chars[..SEAT_COL - 1 - tail].iter().chain(['…'].iter()).chain(chars[chars.len() - tail..].iter()).collect()
}

fn sum_text(totals: &Value, key: &str) -> String {
    let unknown = totals["coverage"][key]["unknown"].as_i64().unwrap_or(0) > 0;
    match totals[key].as_i64() {
        None if unknown => "UNKNOWN".into(),
        None => "none".into(),
        Some(v) if unknown => format!("{v} measured"),
        Some(v) => v.to_string(),
    }
}

fn total_text(totals: &Value, key: &str) -> String {
    let c = &totals["coverage"][key];
    if c["unknown"].as_i64().unwrap_or(0) > 0 {
        format!("{} ({} measured, {} unknown)", n(&totals[key]), c["measured"], c["unknown"])
    } else {
        n(&totals[key])
    }
}

fn key429_read(state_root: &std::path::Path) -> Value {
    let mut out = Map::new();
    match crate::key429::read_memo(state_root) {
        Ok(memo) => {
            out.extend(memo);
            out.insert("why".to_owned(), Value::Null);
        }
        Err(why) => {
            out.insert("keys".to_owned(), Value::Null);
            out.insert("why".to_owned(), Value::from(why));
        }
    }
    Value::Object(out)
}

fn go_limits_read(state_root: &std::path::Path, s: &Settings, now: f64) -> Value {
    if matches!(crate::golimits::record_path(state_root).try_exists(), Ok(false))
        && !crate::vendorread::go_account(&crate::vendorread::credentials(state_root, s))
    {
        return Value::Null;
    }
    let (rec, why) = crate::golimits::read(state_root, s, now);
    json!({ "record": rec, "why": why })
}

fn key429_memo(read: &Value) -> Result<&Map<String, Value>, &str> {
    match read["why"].as_str() {
        Some(why) => Err(why),
        None => read.as_object().filter(|m| m.get("keys").is_some_and(Value::is_array)).ok_or("the key 429 record did not read"),
    }
}

fn lines(got: &Value, s: &Settings, viewer: Option<&str>) -> Vec<String> {
    let strs = |v: &Value| v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
    let mut out = vec![HEAD.to_owned()];
    match got["mode_lines"].as_array() {
        Some(_) => out.extend(strs(&got["mode_lines"])),
        None => out.push("  modes UNKNOWN: the pool publication did not read".into()),
    }
    out.extend(got["hub_roof"]["line"].as_str().map(str::to_owned));
    out.extend(strs(&got["pool_lines"]));
    out.extend(strs(&got["spend_notes"]).into_iter().map(|n| format!("  key spend {n}")));
    if !got["go_usage"].is_null() {
        out.extend(crate::goallowance::lines_of_board(&got["go_usage"]));
    }
    out.extend(crate::keybudget::lines(&got["budgets"]));
    out.extend(crate::key429::lines(key429_memo(&got["key429"]), got["at"].as_f64().unwrap_or(0.0), s.number("bones.key429.stale_s").unwrap_or(300.0)));
    // The usage fold's own counts, in words: how many request rows it read and how many it excluded, by class, so no
    // reader takes a bare total for a measured one. An all-invalid window says it measured nothing rather than 0.
    let uf = &got["usage_fold"];
    if !uf.is_null() {
        let said = |k: &str| uf[k].as_i64().unwrap_or(0);
        if uf["measured"].as_bool() == Some(false) {
            out.push(format!("  usage fold: UNKNOWN, {} — {} read, {} excluded", uf["why"].as_str().unwrap_or("no row carried a usable measurement"), said("request_rows_read"), said("request_rows_excluded")));
        } else {
            let classes: Vec<String> = uf["excluded"].as_object().into_iter().flatten().map(|(k, n)| format!("{n} {k}")).collect();
            out.push(format!("  usage fold: {} request row{} counted, {} excluded{}", said("request_rows_counted"),
                             if said("request_rows_counted") == 1 { "" } else { "s" }, said("request_rows_excluded"),
                             if classes.is_empty() { String::new() } else { format!(" ({})", classes.join(", ")) }));
        }
    }
    out.extend(strs(&got["api_credit"]["lines"]));
    if let Ok(sum) = serde_json::from_value::<fleetd_tasks::brief::DailySummary>(got["tier_briefs"].clone()) {
        out.push(fleetd_tasks::brief::daily_line(&sum));
    }
    out.extend(crate::familyboard::lines(got["family_lanes"].as_array().map(Vec::as_slice).unwrap_or_default()));
    let go_limits = &got["go_limits"];
    if !go_limits.is_null() {
        out.extend(crate::golimits::lines(
            go_limits.get("record").filter(|r| !r.is_null()),
            go_limits["why"].as_str(),
        ));
    }
    let projects = got["projects"].as_object().cloned().unwrap_or_default();
    if projects.is_empty() {
        out.push("  no seats to show".into());
    }
    let mut keys: Vec<&String> = projects.keys().collect();
    keys.sort_by_key(|k| (k.as_str() == UNPLACED, k.as_str()));
    let title_chars = s.number("burst.title_chars").unwrap_or_default() as usize;
    for key in keys {
        let group = &projects[key.as_str()];
        let (seats, totals) = (group["seats"].as_array().map(Vec::as_slice).unwrap_or_default(), &group["totals"]);
        let seat = |r: &Value| py(&r["seat"]);
        let unknowns: Vec<String> = seats.iter().filter(|r| r["running"].is_null()).map(|r| format!("{} running unread", seat(r)))
            .chain(seats.iter().filter(|r| !r["cap_why"].is_null()).map(|r| format!("{} cap unread", seat(r))))
            .chain(seats.iter().filter(|r| r["authorized_uncapped"] == true).map(|r| format!("{} uncapped", seat(r)))).collect();
        let cap = sum_text(totals, "authorized_cap");
        let borrow_clause = crate::lend::ProjectBorrow::line_clause(&group["borrowing"])
            .map_or_else(String::new, |c| format!("; {c}"));
        out.push(format!("{key}  ({} seat{}, {} running {}{}{borrow_clause})", seats.len(), if seats.len() == 1 { "" } else { "s" },
                         sum_text(totals, "running"),
                         if cap != "none" { format!("of {cap} authorized") } else { "and no authorized cap".into() },
                         if unknowns.is_empty() { String::new() } else { format!("; {}", unknowns.join(", ")) }));
        out.push(format!("  measured totals: effective {}, AVAILABLE {}, overcommitted {}; {} unknown", total_text(totals, "effective_cap"),
                         total_text(totals, "available"), total_text(totals, "overcommitted"), totals["unknown"]));
        let counts: Vec<String> = LOAD_WORDS.iter().filter_map(|w| {
            let c = group["counts"][*w].as_i64().unwrap_or(0);
            (c > 0 || !matches!(*w, "UNKNOWN" | ANSWERS)).then(|| format!("{c} {w}"))
        }).collect();
        out.push(format!("  load: {}", counts.join(", ")));
        let needs: Vec<String> = group["needs_work"].as_array().into_iter().flatten().map(|x| format!("{} +{}", py(&x["seat"]), x["more"])).collect();
        out.push(format!("  NEEDS WORK: {}", if needs.is_empty() { "no seat".into() } else { needs.join(", ") }));
        if let Some(l) = group["ledger"].as_i64() {
            out.push(format!("  ledger: {l} open"));
        }
        if let Some(briefs) = group["needs_brief"].as_array().filter(|a| !a.is_empty()) {
            const BRIEF_CAP: usize = 12;
            let me = viewer.map(str::trim).filter(|v| !v.is_empty());
            let (mine, others): (Vec<&Value>, Vec<&Value>) = briefs.iter().partition(|b| {
                me.is_some_and(|m| b["owed_by"].as_str().is_some_and(|o| o.eq_ignore_ascii_case(m)))
            });
            let fmt_brief = |b: &Value| {
                let age = fleetd_tasks::brief::format_age(b["age_s"].as_f64().unwrap_or(0.0));
                let missing: Vec<&str> = b["missing"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                let state = match b["grace_remaining_s"].as_f64() {
                    Some(rem) => format!(" [grace {} left]", fleetd_tasks::brief::format_age(rem)),
                    None => " [stopped]".to_owned(),
                };
                let self_note = if b["self_brief_ignored"] == true {
                    " (self-written brief lines ignored until a stronger seat answers)"
                } else {
                    ""
                };
                format!(
                    "    {} -> {} (owed by {}, {}; missing: {}){self_note}{state}",
                    py(&b["id"]), py(&b["seat"]), py(&b["owed_by"]), age, missing.join(", ")
                )
            };
            if mine.is_empty() {
                out.push(format!("  needs a brief ({} row{}):", briefs.len(), if briefs.len() == 1 { "" } else { "s" }));
                out.extend(others.iter().take(BRIEF_CAP).map(|b| fmt_brief(b)));
                if others.len() > BRIEF_CAP {
                    out.push(format!("    +{} more needing a brief", others.len() - BRIEF_CAP));
                }
            } else {
                out.push(format!(
                    "  needs a brief ({} row{}; {} owed by {}, shown whole):",
                    briefs.len(),
                    if briefs.len() == 1 { "" } else { "s" },
                    mine.len(),
                    me.unwrap_or("you"),
                ));
                out.extend(mine.iter().map(|b| fmt_brief(b)));
                out.extend(others.iter().take(BRIEF_CAP).map(|b| fmt_brief(b)));
                if others.len() > BRIEF_CAP {
                    out.push(format!("    +{} more needing a brief (owed by others)", others.len() - BRIEF_CAP));
                }
            }
        }
        let pri = &group["priorities"];
        if pri.is_null() {
            out.push("  priorities: UNKNOWN (task fold not read)".into());
        } else {
            let ranks = strs(&pri["ranks"]);
            let rows = pri["rows"].as_array().map(Vec::as_slice).unwrap_or_default();
            out.push(format!("  priorities (owner-asked, then {}; every {}, the rest up to {} lanes):{}", ranks.join(", then "),
                             ranks.first().map_or("", String::as_str), sum_text(totals, "effective_cap"),
                             if rows.is_empty() { " none open" } else { "" }));
            for it in rows {
                let owner = it["owner"].as_str().filter(|o| !o.is_empty()).map_or_else(|| "no owner".into(), |o| format!("held by {o}"));
                out.push(format!("    {}{} {}: {} — {owner}", if it["asked"] == true { "[owner-asked] " } else { "" }, py(&it["id"]),
                                 py(&it["priority"]), title(&py(&it["title"]), title_chars)));
            }
            for (p, c) in pri["more"].as_object().into_iter().flatten() {
                out.push(format!("    +{c} more {p}"));
            }
        }
        out.push(format!("  {:<24} {:<10} {:<13} {:>8} {:<34} {:>10} {:>9} {:>9}  {:<12} {}", "seat", "class", "live", "cap", "cap source",
                         "running", "effective", "AVAILABLE", "held", "load"));
        for r in seats {
            let name = seat(r);
            let cap = if !r["cap_why"].is_null() { "UNKNOWN".into() } else if r["cap"].is_null() { "uncapped".into() } else { py(&r["cap"]) };
            let source = title(&py_or(if r["cap_why"].is_null() { &r["cap_source"] } else { &r["cap_why"] }, "UNKNOWN"), SOURCE_COL);
            let run = match (r["running"].as_i64(), r["parked"].as_i64()) {
                (None, _) => "UNKNOWN".into(),
                (Some(c), Some(p)) if p > 0 => fleetd_bones::lane_passes::lanes_text(Some(c), r["effective_cap"].as_i64(), Some(p), r["alive_limit"].as_i64()),
                (Some(c), _) => format!("{c} observed"),
            };
            let held = match r["held_rows"].as_i64() {
                None => "UNKNOWN rows".into(),
                Some(0) => "-".into(),
                Some(h) => format!("{h} row{}", if h == 1 { "" } else { "s" }),
            };
            let klass = r["klass"].as_str().unwrap_or("UNKNOWN");
            let word = py_or(&r["live"], "UNKNOWN");
            let walled = r["free_places"]["held"]["why"] == "walled" && word != fleetd_seats::state::WORKING;
            let live: String = if walled { "Walled" } else { fleetd_seats::state::shown(&word) }.chars().take(13).collect();
            out.push(format!("  {:<24} {:<10} {:<13} {:>8} {:<34} {:>10} {:>9} {:>9}  {:<12} {}: {}", seat_name(&name), klass, live, cap,
                             source, run, n(&r["effective_cap"]), n(&r["available"]), held, py(&r["load"]), py(&r["load_why"])));
            out.push(format!("    {name} family {}, role {}", py_or(&r["family"], "UNKNOWN"), py_or(&r["role"], "-")));
            let ev = &r["effective_cap_evidence"];
            let from = match ev["source"].as_str() {
                Some(src) if ev["fallback"] != true => format!(" from {src}, pool {}", n(&ev["pool_id"])),
                _ => format!(" ({})", py_or(&r["effective_why"], "UNKNOWN")),
            };
            // Each binding width word with its age and its because (capacity.rs width_door), so a stale word reads stale.
            let words = r["qualification"]["words"].as_array().map(|w| w.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                .filter(|w| !w.is_empty()).map_or_else(String::new, |w| format!(" [{}]", w.join("; ")));
            let would = r["planner_would_give"].as_i64().map_or_else(String::new, |w| format!("; planner would give {w}"));
            let planned = r["plan_cap"].as_i64().map_or_else(String::new, |p| format!("; the plan's split gives {p}"));
            out.push(format!("    {name} qualified {}{words}; measured ceiling {}{would}{planned}{from}", n(&r["qualification"]["count"]), n(&r["effective_cap"])));
            let reached = &r["reached_429"];
            let saw = match reached["state"].as_str() {
                Some("measured") => format!("{} / {} requests over the last {} min", n(&reached["reached"]), n(&reached["requests"]), n(&reached["window_min"])),
                Some("no_traffic") => format!("no traffic (0 requests over the last {} min)", n(&reached["window_min"])),
                Some("no_proxy") => format!("no proxy ({})", py_or(&reached["why"], "the seat runs no proxy")),
                _ => format!("UNKNOWN ({})", py_or(&reached["why"], "no reading")),
            };
            out.push(format!("    {name} authorized subagent_cap {cap}; reached-seat 429s {saw} — this seat's own line, the one \
                              it reads for its own width"));
            if let Some(tools) = r["tools_words"].as_str() {
                let mood = if r["mood_asks"].is_null() { "mood: UNKNOWN (no seat token)".to_owned() } else { fleetd_seats::mood::ask_words(&r["mood_asks"]) };
                out.push(format!("    {name} {tools}; {mood}"));
            }
            if let Some(src) = r["cap_source"].as_str().filter(|x| !x.is_empty()) {
                out.push(format!("    {name} cap: {src}"));
            }
            if let Some(ended) = r["cap_expired"].as_str() {
                out.push(format!("    {name} cap expired: {ended}"));
            }
            for line in strs(&r["exemptions"]) {
                out.push(format!("    {name} exemption: {line}"));
            }
            for line in strs(&r["timed_words"]) {
                out.push(format!("    {name} timed word: {line}"));
            }
            for field in ["cap", "running", "beacon", "live"] {
                if let Some(why) = r[format!("{field}_why")].as_str().filter(|x| !x.is_empty()) {
                    out.push(format!("    {name} {field}: {why}"));
                }
            }
        }
    }
    if let Some(lines) = got["seat_tools_fold"]["lines"].as_array() {
        out.extend(lines.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let hidden = got["hidden"].as_object().cloned().unwrap_or_default();
    let total: i64 = hidden.values().filter_map(Value::as_i64).fold(0i64, i64::saturating_add);
    if total > 0 {
        let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
        for (w, c) in &hidden {
            let slot = counts.entry(fleetd_seats::state::shown(w)).or_default();
            *slot = slot.saturating_add(c.as_i64().unwrap_or(0));
        }
        let said: Vec<String> = counts.iter().map(|(w, c)| format!("{w} {c}")).collect();
        out.push(format!("  hidden: {total} down or at rest seat record{} ({}); --all lists them", if total == 1 { "" } else { "s" },
                         said.join(", ")));
    }
    out.extend(strs(&got["exemptions_elsewhere"]).into_iter().map(|w| format!("  seat word on no board seat: {w}")));
    out.extend(got["dated_words"].as_array().into_iter().flatten().filter_map(|r| r["line"].as_str()).map(str::to_owned)
        .map(|w| format!("  dated word: {w}")));
    out.extend(strs(&got["unread"]).into_iter().map(|w| format!("  unread: {w}")));
    out
}

/// The seat-exemption review over the register this board read (fleetd_seats::exemptions::read_estate), under the
/// board's settings; the user manager's units are read only when a reason names a unit or a mechanism.
/// None when the register did not read (the board already says so).
fn exemptions_of(call: &Verb, inputs: &Inputs, s: &Settings) -> Option<Result<fleetd_seats::exemptions::Reading, String>> {
    let recorded: Vec<String> = inputs.register.as_ref().ok()?.keys().cloned().collect();
    let rules = fleetd_seats::exemptions::Review::read(&|key| s.get(key));
    Some(fleetd_seats::exemptions::read_estate(call.state_root, recorded, &rules, &fleetd_infra::unit_census::user_units, call.now))
}

#[cfg(test)]
mod used_as_tests {
    use super::*;

    #[test]
    fn used_as_of_reads_credit_and_strength_from_the_facts_alone() {
        let named = || vec!["none=claude,codex".to_owned(), "say=gemini".to_owned(), "default=brief".to_owned()];
        let prepaid = StrengthFacts { prepaid: true, tier_briefs: named(), ..Default::default() };
        assert_eq!(used_as_of(Some("claude"), &prepaid).used_as, UsedAs::Advisor);
        let shut = StrengthFacts { credit_shut: true, ..prepaid.clone() };
        assert_eq!(used_as_of(Some("claude"), &shut).used_as, UsedAs::None);
        let answers = StrengthFacts { answers_only: true, tier_briefs: named(), ..Default::default() };
        assert_eq!(used_as_of(Some("codex"), &answers).used_as, UsedAs::Advisor);
        let cheap = StrengthFacts { tier_briefs: vec!["default=brief".to_owned()], ..Default::default() };
        assert_eq!(used_as_of(Some("gemini"), &cheap).used_as, UsedAs::Builder);
        let unknown = StrengthFacts { prepaid: true, tier_briefs: named(), ..Default::default() };
        let got = used_as_of(Some("unknown"), &unknown);
        assert_eq!(got.used_as, UsedAs::Builder);
        assert_eq!(got.why, "strength not named");
        // A whole rest is none, whatever the credit says, even when family is unknown.
        let rested = StrengthFacts { rested: true, ..prepaid };
        assert_eq!(used_as_of(Some("claude"), &rested).used_as, UsedAs::None);
        assert_eq!(used_as_of(Some("unknown"), &rested).used_as, UsedAs::None);
        assert_eq!(used_as_of(None, &shut).used_as, UsedAs::None);
        assert_eq!(UsedAs::Advisor.word(), "advisor");
    }
}

#[cfg(test)]
mod wave3_hardening_tests {
    use super::*;

    #[test]
    fn a_task_that_waits_is_no_overload() {
        let th = Thresholds { own: Some(1), margin: Some(1), idle: Some(1), need: Some(1), uncapped_width: None };
        let said = |ready| load_verdict_ready(Some(24), Some(0), Some(41), &th, false, None, ready, LoadPosture::open());
        let (word, why, _) = said(Some(9));
        assert_eq!((word.as_str(), why.as_str()), ("OVERLOADED", "holds 41 tasks: 24 at work, 9 could start now with 0 places free; \
                    hand off 8 (the other 8 wait for a date, an event or another task)"));
        let (word, why, _) = said(Some(1));
        assert_eq!(word, "OK", "one startable task is within the margin: {why}");
        assert!(why.contains("nothing to hand off"), "{why}");
        let (word, why, _) = said(None);
        assert_eq!(word, "OVERLOADED");
        assert_eq!(why, "holds 41 rows, runs at most 25; hand off 16 (startable tasks were not counted)");
    }

    #[test]
    fn handoff_rows_counts_the_idle_lanes_tail_only_beyond_margin() {
        let th = Thresholds { own: Some(1), margin: Some(2), idle: Some(1), need: Some(1), uncapped_width: Some(3) };
        let count = |held| handoff_rows(Some(1), Some(2), held, None, &th, false, LoadPosture::open());
        assert_eq!(count(None), 0);
        assert_eq!(count(Some(6)), 0); // four runnable plus the margin
        assert_eq!(count(Some(7)), 3); // hand off the full excess, not just the row beyond the margin
        let (word, why, _) = load_verdict(Some(1), Some(2), Some(7), &th, false, None, LoadPosture::open());
        assert_eq!(word, "IDLE LANES");
        assert!(why.ends_with("; hand off 3 (startable tasks were not counted)"), "{why}");
        assert_eq!(handoff_rows(Some(1), None, Some(7), None, &th, false, LoadPosture::open()), 0);
        assert_eq!(handoff_rows(Some(1), None, Some(7), None, &th, true, LoadPosture::open()), 3);
        let unread = Thresholds { idle: None, ..th };
        assert_eq!(handoff_rows(Some(1), Some(2), Some(7), None, &unread, false, LoadPosture::open()), 0);
    }

    #[test]
    fn a_blocked_only_waiting_list_offers_no_start() {
        let th = Thresholds { own: Some(0), margin: Some(2), idle: Some(1), need: Some(1), uncapped_width: None };
        // 0 running, 1 free lane, 4 held (2 waiting once the seat's own 2 are counted), none of them startable.
        let held_th = Thresholds { own: Some(2), ..th };
        let (word, why, more) = load_verdict_ready(Some(0), Some(1), Some(4), &held_th, false, None, Some(0), LoadPosture::open());
        assert_eq!(word, "OK", "no startable row is no idle lane: {why}");
        assert!(!why.contains("start 1"), "{why}");
        assert!(why.contains("2 held") && why.contains("0 of the 4 held rows"), "the raw count stays said: {why}");
        assert_eq!(more, None);
        // One free lane, two startable rows: start exactly one, and say the cap.
        let (word, why, _) = load_verdict_ready(Some(0), Some(1), Some(4), &held_th, false, None, Some(2), LoadPosture::open());
        assert_eq!(word, "IDLE LANES");
        // One free lane is the binding limit here, not the ready rows: start one, no ready cap said.
        assert!(why.contains("start 1") && !why.contains("start 2"), "{why}");
        assert!(!why.contains("capped by"), "the lanes, not the rows, cap it: {why}");
        // Two free lanes, two startable rows: no cap is said (the tail after the count may be empty).
        let (_, why, _) = load_verdict_ready(Some(0), Some(2), Some(4), &held_th, false, None, Some(2), LoadPosture::open());
        assert!(why.contains("start 2") && !why.contains("capped by"), "{why}");
        // Lane-fill holds one of its two rows as the last helper left it: that one is no start, and is said.
        let root = std::env::temp_dir().join(format!("g5-board-starter-{}", std::process::id()));
        std::fs::create_dir_all(root.join(".state/lanefill")).unwrap();
        std::fs::write(root.join(".state/lanefill/seat-q.json"), r#"{"tried":{"task/1":{"rev":"r1","at":1.0}}}"#).unwrap();
        let sample = serde_json::json!({"seat": "seat-q", "headless_helpers": true, "under": true, "queued": true, "queued_n": 2,
            "rows": ["task/1", "task/2"], "revs": {"task/1": "r1", "task/2": "r2"}, "cap": 3, "running": 0});
        assert_eq!(starter_ready(&root, Some(2), &sample), (Some(1), "; 1 wait for a close or a new step of the agent".to_owned()));
        std::fs::remove_dir_all(&root).unwrap();
        // An uncounted reading (None) is not zero: the words are as before.
        let (word, why, _) = load_verdict(Some(0), Some(1), Some(4), &th, false, None, LoadPosture::open());
        assert_eq!(word, "IDLE LANES");
        assert!(why.contains("start 1"), "{why}");
    }

    /// 23 of them were native records whose clock read `active` (revised after running late), which `union::task_row`
    /// folds to `in_progress`; the ready test and row_reason both read that fold as a seat at work. Shapes are the real
    /// fold's, over made-up seats. RED BEFORE: 2 startable (the open record and the ledger open row).
    #[test]
    fn a_native_rows_clock_is_not_a_seat_at_work() {
        let (seat, proj) = ("seat-q", "proj-r");
        let native = |id: &str, state: &str, extra: Value| {
            let mut rec = json!({"id": id, "kind": "task", "state": state, "owner": seat, "project": proj, "ev": "comment",
                                 "by": seat, "refs": [], "comments": [], "ts": 1797000000.0});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                rec[k] = v;
            }
            Value::Object(fleetd_tasks::union::task_row(rec.as_object().unwrap()))
        };
        let rows = vec![
            native("task/1", "open", json!({})),
            native("task/2", "active", json!({"ev": "revise"})),
            native("task/3", "late", json!({})),
            native("task/4", "active", json!({"refs": ["claimed:seat-other"]})),
            native("task/5", "active", json!({"ev": "close_proposal", "close_proposal": {"by": seat, "project": proj, "reason": "met"}})),
            native("task/6", "active", json!({"project": "proj-g"})),
            json!({"id": "task/7", "status": "in_progress", "owner": seat, "project": proj, "refs": [], "comments": []}),
            json!({"id": "task/8", "status": "open", "owner": seat, "project": proj, "refs": [], "comments": []}),
        ];
        assert_eq!(rows[1]["status"], "in_progress", "the fold still says in_progress for the load readers");
        let root = std::env::temp_dir().join(format!("g5-board-startable-{}", std::process::id()));
        let mut resolver = ProjectResolver::new(&root);
        let ready = vec!["open".to_owned()];
        let finished = fleetd_tasks::finished::Finished::empty(&root, 0.0);
        let got = startable_rows(&rows, seat, proj, &mut resolver, &ready, &finished);
        assert_eq!(got, 4, "open, active and late native records plus the ledger open row are startable");
        assert_eq!(fleetd_tasks::actuator::row_reason_in(&rows[1], seat, None), Ok(None), "an active clock is no hold");
        assert_eq!(fleetd_tasks::actuator::row_reason_in(&rows[6], seat, None), Ok(Some(("in progress".to_owned(), false))),
                   "a ledger row's in_progress is a seat's own word that it started");
        assert_eq!(startable_rows(&rows, "seat-other", proj, &mut resolver, &ready, &finished), 0, "another seat's rows are not its");
    }

    #[test]
    fn startable_rows_respects_machine_proof_seat_rename_and_project_alias_on_close_proposal() {
        let root = std::env::temp_dir().join(format!("board-awaiting-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj_dir = root.join("proj-r");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(
            root.join("registry.json"),
            serde_json::to_string(&json!({"projects": {"proj-r": {"path": proj_dir.to_str().unwrap(), "aliases": ["proj-alias"]}}})).unwrap(),
        ).unwrap();
        std::fs::write(
            root.join(".state/actors.json"),
            serde_json::to_string(&json!({
                "by_name": {"seat-old": "a1", "seat-q": "a1", "other-old": "a2", "seat-other": "a2"},
                "actors": {
                    "a1": {"actor_id": "a1", "canonical_name": "seat-q", "aliases": ["seat-old"]},
                    "a2": {"actor_id": "a2", "canonical_name": "seat-other", "aliases": ["other-old"]},
                }
            })).unwrap(),
        ).unwrap();

        let (seat, proj) = ("seat-q", "proj-r");
        let native = |id: &str, extra: Value| {
            let mut rec = json!({"id": id, "kind": "task", "state": "active", "owner": seat, "project": proj,
                                 "ev": "close_proposal", "by": seat, "refs": [], "comments": [], "ts": 1797000000.0});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                rec[k] = v;
            }
            Value::Object(fleetd_tasks::union::task_row(rec.as_object().unwrap()))
        };
        let rows = vec![
            // Held: machine trunk proof after close_proposal (non-admin actor, rank=measured).
            native("task/1", json!({
                "ev": "observed", "by": "trunk-meter", "at": 200.0,
                "observed": {"by": "trunk-meter", "rank": "measured", "ts": 200.0},
                "close_proposal": {"by": seat, "project": proj, "at": 100.0, "reason": "met"},
            })),
            // Held: renamed seat + project alias.
            native("task/2", json!({
                "ev": "close_proposal", "by": "seat-old", "at": 100.0,
                "close_proposal": {"by": "seat-old", "project": "proj-alias", "at": 100.0, "reason": "met"},
            })),
            // Held: renamed seat + project alias + machine trunk proof.
            native("task/3", json!({
                "ev": "observed", "by": "trunk-meter", "at": 200.0,
                "observed": {"by": "trunk-meter", "rank": "measured", "ts": 200.0},
                "close_proposal": {"by": "seat-old", "project": "proj-alias", "at": 100.0, "reason": "met"},
            })),
            // Startable: CLI observed (rank=told) supersedes proposal.
            native("task/4", json!({
                "ev": "observed", "by": "lead-seat", "at": 200.0,
                "observed": {"by": "lead-seat", "rank": "told", "ts": 200.0},
                "close_proposal": {"by": seat, "project": proj, "at": 100.0, "reason": "met"},
            })),
            // Startable: different seat's former alias filed the proposal.
            native("task/5", json!({
                "ev": "close_proposal", "by": "other-old", "at": 100.0,
                "close_proposal": {"by": "other-old", "project": proj, "at": 100.0, "reason": "met"},
            })),
            // Startable: post-proposal lead comment even if followed by machine proof.
            native("task/6", json!({
                "ev": "observed", "by": "trunk-meter", "at": 200.0,
                "observed": {"by": "trunk-meter", "rank": "measured", "ts": 200.0},
                "comments": [{"by": "lead-seat", "at": 150.0, "text": "needs fix"}],
                "close_proposal": {"by": seat, "project": proj, "at": 100.0, "reason": "met"},
            })),
        ];
        let mut resolver = ProjectResolver::new(&root);
        let ready = vec!["open".to_owned()];
        let finished = fleetd_tasks::finished::Finished::empty(&root, 0.0);
        let got = startable_rows(&rows, seat, proj, &mut resolver, &ready, &finished);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(got, 2, "task/4 and task/6 have their answer; task/1..3 wait on close confirmation, and task/5's proposal still waits for the lead");
    }

    // danger: stuck: a finished row counted startable has a seat start work that only waits for the lead.
    #[test]
    fn a_cure_awaiting_the_version_is_no_row_to_start() {
        let root = std::env::temp_dir().join(format!("g5-board-finished-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (seat, proj) = ("seat-q", "proj-r");
        let sha = "c".repeat(40);
        let other = "d".repeat(40);
        let cured = |id: &str, commit: &str| {
            json!({"id": id, "status": "open", "owner": seat, "project": proj, "refs": [], "comments": [],
                   "observed": {"by": "trunk-meter", "rank": "measured", "ts": 1797000000.0,
                                "commit": {"repo": "/repo", "sha": commit, "trunk": "origin/main"}}})
        };
        let rows = vec![
            cured("task/7", &sha),
            cured("task/8", &other),
            json!({"id": "task/9", "status": "open", "owner": seat, "project": proj, "refs": [], "comments": []}),
        ];
        let mut waits = fleetd_tasks::finished::VersionWaits::new();
        waits.insert("/repo".to_owned(), [sha.clone()].into_iter().collect());
        let finished = fleetd_tasks::finished::Finished::of(&root,
            rows.iter().filter_map(Value::as_object), 200.0, std::time::Duration::from_secs(1), Some(waits));
        let mut resolver = ProjectResolver::new(&root);
        let ready = vec!["open".to_owned()];
        let got = startable_rows(&rows, seat, proj, &mut resolver, &ready, &finished);
        // The control: with no version waits resolved every row is startable, so the count above is the filter's.
        let mut resolver = ProjectResolver::new(&root);
        let all = startable_rows(&rows, seat, proj, &mut resolver, &ready, &fleetd_tasks::finished::Finished::empty(&root, 200.0));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(all, 3, "control: every row startable when no version wait is known: {all}");
        assert_eq!(got, 2, "task/7's cure waits for the version; task/8's is not waiting and task/9 is plain: {got}");
    }

    #[test]
    fn wave3_no_proxy_rejects_non_regular_config_yaml_and_hidden_sum_saturates() {
        let dir = std::env::temp_dir().join(format!("g5-board-w3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config.yaml")).unwrap();

        let seat = crate::capacity::Seat {
            name: "seat-a".to_owned(),
            family: Ok("claude".to_owned()),
            project: Some("proj".to_owned()),
            gone: None,
            record: Some(json!({
                "harness": "claude-native",
                "directory": dir.to_str().unwrap(),
            })),
        };
        let res = no_proxy(&seat);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            res.is_err(),
            "directory named config.yaml must be rejected, not treated as a proxy config: {res:?}"
        );

        let doc = json!({
            "hidden": {"retired": i64::MAX, "archived": 5},
        });
        let rendered = lines(&doc, &Settings::empty(), None);
        assert!(
            rendered.iter().any(|l| l.contains("hidden:")),
            "hidden summary must saturate without i64 overflow: {rendered:?}"
        );
    }

    #[test]
    fn board_all_skips_unused_seat_model_transcript_reads() {
        use std::io::Write;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("g5-board-seatmodel-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::create_dir_all(root.join(".state")).unwrap();

        let now = 1_800_000_000.0;
        let mut roster = Map::new();
        let mut live_map = BTreeMap::new();
        let pad = "x".repeat(480);

        for i in 0..12 {
            let seat = format!("seat-{i:02}");
            let sid = format!("sess-{i:02}");
            let home = root.join(format!("homes/{seat}"));
            let proj = home.join("projects/p");
            std::fs::create_dir_all(&proj).unwrap();
            let tx = proj.join(format!("{sid}.jsonl"));
            {
                let mut f = std::fs::File::create(&tx).unwrap();
                let mut written = 0usize;
                let user_line = format!("{}\n", json!({"type": "user", "text": pad}));
                while written < (384 << 10) {
                    f.write_all(user_line.as_bytes()).unwrap();
                    written += user_line.len();
                }
                let model_line = format!(
                    "{}\n",
                    json!({
                        "type": "assistant",
                        "message": {
                            "model": format!("claude-opus-4-6-{i:02}"),
                            "role": "assistant",
                            "content": []
                        }
                    })
                );
                f.write_all(model_line.as_bytes()).unwrap();
                f.flush().unwrap();
            }
            let rec = json!({
                "seat": seat,
                "harness": "claude-native",
                "family": "claude",
                "project": "fleet",
                "config_home": home.to_string_lossy(),
                "session": sid,
            });
            std::fs::write(root.join(format!("seats/{seat}.json")), rec.to_string()).unwrap();
            roster.insert(seat.clone(), json!({"seat": seat, "project": "fleet"}));
            live_map.insert(seat, Ok("Working".to_owned()));
        }
        std::fs::write(chat_dir.join(".roster.json"), Value::Object(roster).to_string()).unwrap();
        std::fs::write(root.join("settings.json"), json!({"proxy429.journal": false}).to_string()).unwrap();

        let sources = Sources {
            chat_dir: Some(chat_dir),
            live: Some(Arc::new(move |_| live_map.clone())),
            ..Sources::default()
        };
        let verb = crate::Verb {
            state_root: &root,
            caller: Default::default(),
            stdin: None,
            now,
            sources: &sources,
            deadline: None,
        };

        // `--json --all` never publishes seat-facts.json, so it must NOT read 12 x 256 KiB = 3 MiB of transcripts.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let ans_all = serve(&verb, &["--json".into(), "--all".into()]);
        let all_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert_eq!(ans_all.rc, 0, "board --json --all failed: {:?}", ans_all.lines);
        eprintln!("[METRIC board_all_12seats_rchar] all_rchar={all_rchar}B");
        assert!(
            all_rchar < 512 * 1024,
            "board --json --all must skip unused seat_model transcript reads; read {all_rchar} B (12 x 256 KiB = 3 MiB)"
        );
        assert!(
            !root.join(".state/rulehost/seat-facts.json").exists(),
            "--all board must not publish seat-facts.json"
        );

        // Unfiltered `--json` DOES publish seat-facts.json with transcript-derived models.
        let ans_plain = serve(&verb, &["--json".into()]);
        assert_eq!(ans_plain.rc, 0, "board --json failed: {:?}", ans_plain.lines);
        let facts_raw = std::fs::read_to_string(root.join(".state/rulehost/seat-facts.json"))
            .expect("unfiltered board must publish seat-facts.json");
        assert!(
            facts_raw.contains("claude-opus-4-6-00"),
            "unfiltered board must still publish transcript served_model into seat-facts.json: {facts_raw}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod no_ceiling_tests {
    use super::{no_ceiling, persist_step, step_anchor};

    #[test]
    fn a_sleeping_or_unread_seat_is_never_called_gone() {
        assert!(no_ceiling(Some("Archived")).contains("down or retired"));
        for word in [Some("Asleep"), Some("Unknown"), Some("Crashed"), None] {
            assert!(!no_ceiling(word).contains("down or retired"), "{word:?}: {}", no_ceiling(word));
        }
        assert!(no_ceiling(Some("Asleep")).contains("at rest"));
    }

    #[test]
    fn step_hold_clears_across_a_wall_non_cut_or_rise_and_clamps_budget_drops() {
        let dwell = 3600.0;
        let t0 = 1_800_000_000.0;
        // Normal cut 10 -> 8 persists (10, t0), and the next pass inside the dwell keeps it.
        assert_eq!(persist_step(Some(8), (10, t0), Some(2)), Some((10, t0)));
        assert_eq!(step_anchor(8, Some((10, t0)), dwell, t0 + 300.0), (10, t0));
        // Past the dwell it advances to the reduced share.
        assert_eq!(step_anchor(8, Some((10, t0)), dwell, t0 + dwell), (8, t0 + dwell));
        // A wall (cap == 0) clears the hold so un-walling never carries pre-wall step_from=10.
        assert_eq!(persist_step(Some(0), (10, t0), Some(2)), None);
        assert_eq!(step_anchor(0, Some((10, t0)), dwell, t0 + 300.0), (0, t0 + 300.0));
        // Steady share (cap == 10) or a rise (cap > 10) does not lock an aging step_at clock.
        assert_eq!(persist_step(Some(10), (10, t0), Some(2)), None);
        assert_eq!(step_anchor(12, Some((10, t0)), dwell, t0 + 300.0), (12, t0 + 300.0));
        // A budget-bounded drop (10 -> 2 under lanes=6) clamps persisted step_from to 2 + 2 = 4.
        assert_eq!(persist_step(Some(2), (10, t0), Some(2)), Some((4, t0)));
    }

    /// danger: stuck: uncached hookless_claims re-reads the claims ledger on every capacity-board run
    #[test]
    fn hookless_claims_caches_settled_claims_book() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-claims-cache-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let path = fleetd_infra::claimsbook::path(&root).unwrap();
        if let Some(p) = path.parent() { std::fs::create_dir_all(p).unwrap(); }
        let mut book = serde_json::Map::new();
        for i in 0..300 {
            book.insert(format!("row-{i}"), serde_json::json!({"holder": "seat-a", "exp_wall": 2_000_000_000.0, "note": "x".repeat(80)}));
        }
        std::fs::write(&path, serde_json::Value::Object(book).to_string()).unwrap();

        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let sources = super::Sources::default();
        let call = crate::Verb {
            state_root: &root,
            caller: Default::default(),
            stdin: None,
            now: 1_900_000_000.0,
            sources: &sources,
            deadline: None,
        };
        assert_eq!(super::hookless_claims(&call, 1_900_000_000.0).unwrap().get("seat-a"), Some(&300));
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..20 {
            assert_eq!(super::hookless_claims(&call, 1_900_000_000.0).unwrap().get("seat-a"), Some(&300));
        }
        let dr = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert!(dr < 4096, "20 warm hookless_claims calls on settled claims book must hit filecache (< 4 KiB), read {dr} B");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod budget_fresh_tests {
    use super::*;

    /// danger: stuck: every `fleet capacity board` call paid a fresh whole-estate read (~8 GB/hr duty_io)
    #[test]
    fn board_fresh_window_serves_the_held_board_without_a_worker() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let budget = Budget::default();
        let shape = || Shape { verb: "board", project: None, all: true };
        let calls = Arc::new(AtomicU64::new(0));
        let compute = |calls: &Arc<AtomicU64>| {
            let calls = Arc::clone(calls);
            move |_: &dyn Fn(&str)| {
                let n = calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(json!({"n": n}))
            }
        };
        let t0 = unix_now();
        // The first call of a shape computes.
        let first = budget.run(shape(), 8.0, 30.0, t0, compute(&calls));
        assert!(matches!(first, Bounded::Done(Ok(_))), "the first board computes");
        // Inside the window the held board answers and no second compute runs.
        let second = budget.run(shape(), 8.0, 30.0, t0 + 10.0, compute(&calls));
        match second {
            Bounded::Done(Ok(got)) => assert_eq!(got["n"], json!(1), "the held board answers inside the window"),
            _ => panic!("inside capacity.board_fresh_s the held board must answer"),
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1, "a call inside the fresh window must not start a worker");
        // Past the window the shape computes again.
        let third = budget.run(shape(), 8.0, 30.0, t0 + 45.0, compute(&calls));
        assert!(matches!(third, Bounded::Done(Ok(_))), "past the window the shape computes");
        assert_eq!(calls.load(Ordering::Relaxed), 2, "past the window a new read runs");
        // 0 disables the window: every call computes.
        let fourth = budget.run(shape(), 8.0, 0.0, t0 + 46.0, compute(&calls));
        assert!(matches!(fourth, Bounded::Done(Ok(_))), "fresh_s 0 computes");
        assert_eq!(calls.load(Ordering::Relaxed), 3, "fresh_s 0 reads every call");
        // Another shape is never served this shape's board.
        let other = budget.run(
            Shape { verb: "board", project: Some("proj".to_owned()), all: false },
            8.0,
            30.0,
            t0 + 47.0,
            compute(&calls),
        );
        assert!(matches!(other, Bounded::Done(Ok(_))), "another shape computes its own board");
        assert_eq!(calls.load(Ordering::Relaxed), 4, "a different shape is not served the held board");
    }

    #[test]
    fn startable_mask_refuses_unbriefed_tier2_row_and_allows_briefed_readonly_or_tier1() {
        let dir = std::env::temp_dir().join(format!("g5-15046-board-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let now = 1_800_000_000.0;
        let _ = fleetd_tasks::brief::live_since(&dir, now - 10.0);
        let unbriefed = json!({
            "id": "task/9101", "kind": "task", "state": "open", "owner": "worker-q",
            "project": "project-a", "title": "Fix thing", "next": "fix it", "created": now
        });
        let briefed = json!({
            "id": "task/9102", "kind": "task", "state": "open", "owner": "worker-q",
            "project": "project-a", "title": "Fix parser crash on empty input", "next": "patch parser",
            "created": now,
            "comments": [{"by": "lead-a", "text": "wrong: crashes\ncause: rust/crates/foo/src/a.rs:12\nkeep: keep public API\ntest: fab test --crate foo\nask: if schema differs"}]
        });
        let readonly = json!({
            "id": "task/9103", "kind": "task", "state": "open", "owner": "worker-q",
            "project": "project-a", "title": "Count open rows", "next": "count rows",
            "created": now, "labels": ["read-only"],
            "comments": [{"by": "lead-a", "text": "wrong: uncounted\ncause: rust/crates/foo/src/a.rs:12\nkeep: no edits\ndone when: prints open row count\nask: if unread"}]
        });
        let rows = vec![unbriefed.clone(), briefed, readonly];
        let mut resolver = ProjectResolver::new(&dir);
        let ready = vec!["open".to_owned()];
        let finished = fleetd_tasks::finished::Finished::empty(&dir, now + 5.0);
        let qwen_mask = startable_mask(&rows, "worker-q", "project-a", Some("qwen4"), None, &mut resolver, &ready, &s, now + 5.0, &finished);
        assert_eq!(qwen_mask, vec![false, true, true], "unbriefed row stopped on qwen4; briefed and read-only allowed");

        let mut claude_row = unbriefed;
        claude_row["owner"] = json!("lead-c");
        let claude_mask = startable_mask(&[claude_row.clone()], "lead-c", "project-a", Some("claude"), None, &mut resolver, &ready, &s, now + 5.0, &finished);
        assert_eq!(claude_mask, vec![true], "tier 1 claude row is not stopped");

        // What the offer judge holds, or dates ahead, is no row to begin on the board, in lane-fill or in the hand line.
        let row = |more: Value| {
            let mut row = claude_row.clone();
            row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            row
        };
        let held = [
            row(json!({"standdown": {"reason": "paused", "by": "lead-a", "ts": now}})),
            row(json!({"comments": [{"by": "lead-a", "text": "HOLD: not yet"}]})),
            row(json!({"close_proposal": {"by": "other", "project": "project-a", "at": now, "reason": "met", "hold_until": 1e15}})),
            row(json!({"next": "not before 2027-03-01: merge"})),
        ];
        let mask = startable_mask(&held, "lead-c", "project-a", Some("claude"), None, &mut resolver, &ready, &s, now + 5.0, &finished);
        assert_eq!(mask, vec![false; 4], "stood down, held, proposed for close and dated rows are not begun");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn board_needs_brief_skips_finished_rows_and_shows_owed_by_me_whole() {
        let root = std::env::temp_dir().join(format!("board-brief-me-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-q"]);
        run_git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "live"]);
        let live_sha = run_git(&["rev-parse", "HEAD"]);
        let estate = root.join("estate");
        let rel_live = estate.join("releases").join(&live_sha);
        std::fs::create_dir_all(&rel_live).unwrap();
        std::os::unix::fs::symlink(&rel_live, estate.join("live")).unwrap();

        let now = 1_800_000_000.0;
        let _ = fleetd_tasks::brief::live_since(&root, now - 60.0);
        std::fs::write(
            root.join("settings.json"),
            json!({
                "proxy429.journal": false,
                fleetd_seats::seathooks::ESTATE_ROOT_KEY: estate.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
        for (seat, fam) in [("worker-q", "qwen4"), ("debtor-a", "claude"), ("other-lead", "claude")] {
            std::fs::write(root.join(format!("seats/{seat}.json")),
                json!({"seat": seat, "harness": "claude-native", "family": fam, "project": "fleet"}).to_string()).unwrap();
        }
        std::fs::write(chat_dir.join(".roster.json"), json!({"worker-q": {"seat": "worker-q", "project": "fleet"}}).to_string()).unwrap();

        let mut rows = Vec::new();
        let mut makers = BTreeMap::new();
        for i in 0..14 {
            let id = format!("task/200{i:02}");
            makers.insert(id.clone(), "debtor-a".to_owned());
            rows.push(json!({"id": id, "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Fix", "next": "fix", "created": now - (i as f64) * 10.0}));
        }
        for i in 0..15 {
            let id = format!("task/100{i:02}");
            makers.insert(id.clone(), "other-lead".to_owned());
            rows.push(json!({"id": id, "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Fix", "next": "fix", "created": now - 5000.0 - (i as f64) * 10.0}));
        }
        makers.insert("task/30001".to_owned(), "debtor-a".to_owned());
        rows.push(json!({"id": "task/30001", "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Done", "next": "fix", "created": now - 9000.0,
            "ev": "close_proposal", "by": "worker-q", "at": now - 10.0,
            "close_proposal": {"by": "worker-q", "project": "fleet", "at": now - 10.0, "reason": "met", "hold_until": 1e15}}));
        makers.insert("task/30002".to_owned(), "debtor-a".to_owned());
        rows.push(json!({"id": "task/30002", "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Live cure", "next": "fix", "created": now - 9000.0,
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": now - 20.0,
                         "commit": {"repo": repo.to_string_lossy(), "sha": live_sha, "trunk": "origin/main"}}}));
        makers.insert("task/30003".to_owned(), "other-lead".to_owned());
        rows.push(json!({"id": "task/30003", "kind": "task", "state": "open", "owner": "worker-q", "project": "fleet", "title": "Reopen", "next": "fix", "created": now - 9000.0,
            "ev": "comment", "by": "other-lead", "at": now - 5.0, "comments": [{"by": "other-lead", "at": now - 5.0, "text": "needs fix"}],
            "close_proposal": {"by": "worker-q", "project": "fleet", "at": now - 10.0, "reason": "met", "hold_until": 1e15}}));

        let (rows_arc, makers_arc) = (Arc::new(rows), Arc::new(makers));
        let sources = Sources {
            chat_dir: Some(chat_dir),
            live: Some(Arc::new(|ns: &[String]| ns.iter().map(|n| (n.clone(), Ok("Working".to_owned()))).collect())),
            tasks: Some(Arc::new(move |_| Ok((*rows_arc).clone()))),
            makers: Some(Arc::new(move |ids: &[String]| ids.iter().filter_map(|id| makers_arc.get(id).map(|m| (id.clone(), m.clone()))).collect())),
            ..Sources::default()
        };
        let budget = Budget::default();
        let anon = serve_held(&crate::Verb { state_root: &root, caller: Default::default(), stdin: None, now: now + 5.0, sources: &sources, deadline: None },
            &["--all".into()], None, None, None, Some(&budget));
        let anon_text = anon.lines.join("\n");
        assert!(
            !anon_text.contains("task/30001")
                && !anon_text.contains("task/30002")
                && anon_text.contains("task/30003")
                && anon_text.contains("+18 more needing a brief")
        );
        let me = serve_held(&crate::Verb { state_root: &root, caller: crate::Caller { seat: Some("debtor-a".into()), ..Default::default() }, stdin: None, now: now + 6.0, sources: &sources, deadline: None },
            &["--all".into()], None, None, None, Some(&budget));
        let mine_text = me.lines.join("\n");
        assert!((0..14).all(|i| mine_text.contains(&format!("task/200{i:02} -> worker-q"))));
        assert!(!mine_text.contains("task/30002"));
        assert!(mine_text.contains("+4 more needing a brief (owed by others)"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
