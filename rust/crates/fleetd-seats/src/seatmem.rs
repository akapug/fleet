//! THE RULE, one pass every `bones.seat_memory.look_s`, for each registered seat whose family has a word in
//! `seats.memory_ceiling_mb`: its own window's VmRSS + VmSwap (`memory`), the ONE conversation its process holds
//! (`session`), its hook record IDLE or ERRORED for `bones.seat_memory.idle_s` (`idle`), and nothing its process still
//! holds (`busy`: an open tool call or a live subagent, an unread answer being no proof of none). Over its ceiling and
//! idle and holding nothing, `relaunch(seat, --expect-pid PID, --keep-rest, --why ...)`; one ask per process (pid and
//! starttime) per `bones.seat_memory.retry_s`; the replacement's first reading within FRESH_LOOKS look intervals of its
//! birth is the `recycled` verdict, and a fresh process still over its ceiling counts toward `bones.seat_memory.unchanged_max`
//! relaunches in a row, past which the bound `held`s and pages once. Every ask, refusal, recycle and hold is a
//! `seat.memory` event; the record `<fleet global>/.state/seat-memory.json` keeps the asks, the unchanged counts and the
//! clocks (`busy`) across restarts.

use crate::bodies::{num, on, read_record, text, words, write_record, Emitted, Pass, Seams, Tick};
use crate::health_read::SeatPassCache;
use crate::SeatsDuty;
use fleetd_bones::clock::{hold, Mount};
use fleetd_bones::seat_passes::SeatMemState;
use fleetd_bones::stack_pass::SeatMemory;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const RECORD: &str = "seat-memory.json";
pub const TICK: &str = "timer:kernel:tick:seat-memory";
pub const CEILING_KEY: &str = "seats.memory_ceiling_mb";
pub const LOOK_KEY: &str = "bones.seat_memory.look_s";
pub const UNCHANGED_KEY: &str = "bones.seat_memory.unchanged_max";
pub const BUSY_PAGE_KEY: &str = "bones.seat_memory.busy_page_s";
/// How many look intervals after its birth a replacement's first reading is still what the relaunch left.
pub const FRESH_LOOKS: f64 = 2.0;
/// The message nodes past which a Devin seat's relaunch starts a fresh conversation, and this bound asks for one (0: off).
pub const NODES_KEY: &str = "seat.devin_resume_max_nodes";

/// What process `pid` still holds that ending it would end: its open tool calls ([`crate::gather::open_calls`]) and the
/// live subagents of the agy conversation `session` it holds. Err: a part that did not read, which is never none.
pub fn held_work(duty: &SeatsDuty, pid: i64, session: &str) -> Result<Vec<String>, String> {
    let calls = crate::gather::open_calls(duty.process_table().as_ref(), pid).ok_or("its process tree did not list")?;
    let mut what: Vec<String> = calls.into_iter().map(|(call, line)| format!("tool call pid {call} ({line})")).collect();
    let count = subagents(duty, pid, session)?;
    if count > 0 {
        what.push(format!("{count} live subagent(s) of conversation {session}"));
    }
    Ok(what)
}

/// What the processes `pids` of the seat of `record` still hold, as a door that ends them asks it ([`what_ends`]): Ok when
/// they hold none, else Err naming it, or why that is UNKNOWN. An unknown ends no process.
pub fn processes_work(duty: &SeatsDuty, record: &Map<String, Value>, pids: &[i32]) -> Result<(), String> {
    let what = what_ends(duty, record, pids);
    if what.is_empty() { Ok(()) } else { Err(what.join("; ")) }
}

/// Everything that ends with the processes `pids` of the seat of `record`, one phrase each: their open tool calls and live
/// subagents ([`held_work`] over the conversations each holds open), and every part of that which is UNKNOWN. Unknown, never
/// "none", are: no pid to ask, presence locks or a process tree that do not read, a record that names no program, and an
/// agy seat of which no process holds a conversation at all (its helpers are counted by that conversation).
pub fn what_ends(duty: &SeatsDuty, record: &Map<String, Value>, pids: &[i32]) -> Vec<String> {
    if pids.is_empty() {
        return vec!["whether it still holds a tool call or a helper is UNKNOWN: no process id names its live process".into()];
    }
    let (mut ends, mut named) = (Vec::new(), false);
    for &pid in pids {
        let unknown = |why: String| format!("whether its process {pid} still holds a tool call or a helper is UNKNOWN: {why}");
        let mut sessions: BTreeSet<String> = match crate::wake::relaunch::agy_presence(duty.proc_dir(), pid) {
            Ok(held) => held.into_keys().collect(),
            Err(why) => { ends.push(unknown(why)); BTreeSet::new() }
        };
        named |= !sessions.is_empty();
        if sessions.is_empty() {
            sessions.insert(String::new()); // its tool calls are read whatever it holds
        }
        for session in &sessions {
            match held_work(duty, i64::from(pid), session) {
                Ok(what) if what.is_empty() => {}
                Ok(what) => ends.push(format!("its process {pid} still holds {}", what.join("; "))),
                Err(why) => ends.push(unknown(why)),
            }
        }
    }
    let helpers = |why: &str| format!("whether it still holds a helper is UNKNOWN: {why}");
    match crate::recipe::program_row(record).map(|f| f.name) {
        None => ends.push(helpers("its record names no program")),
        Some("agy") if !named => ends.push(helpers("no process of it holds a presence lock that names its conversation")),
        Some("devin") => match devin_subagents(duty, record, pids) {
            Ok(running) => ends.extend(running.into_iter().map(|(session, n)| format!("it still holds {n} live subagent(s) of conversation {session}"))),
            Err(why) => ends.push(helpers(&format!("its subagents could not be counted ({why})"))),
        },
        Some(_) => {}
    }
    ends
}

/// {conversation: its running subagents} of every Devin conversation the seat's processes hold that has some, by the
/// bound `census.rs` reader (`HelperCensus::devin_sessions`), falling back to `devin_census` in crate-local unit tests.
/// None where the CLI never made a store. A conversation no lock proves, or a data home its record does not name, is
/// Err: what nobody can name nobody can count, and an uncounted one ends no process.
fn devin_subagents(duty: &SeatsDuty, record: &Map<String, Value>, pids: &[i32]) -> Result<BTreeMap<String, u64>, String> {
    if let Some(hc) = duty.helper_census() {
        return (hc.devin_sessions)(record, pids, duty.proc_dir());
    }
    let store = crate::devinstore::store_of(record).ok_or("its record names no Devin data home")?;
    if matches!(std::fs::symlink_metadata(&store), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(BTreeMap::new());
    }
    let live = duty.devin_census().ok_or("no Devin subagent census is bound")?;
    let since = record.get("started_at").and_then(Value::as_f64);
    let mut running = BTreeMap::new();
    for session in crate::devinstore::held_sessions(&store, duty.proc_dir(), pids)? {
        let count = live(&store, &session, since)?;
        if count > 0 { running.insert(session, count); }
    }
    Ok(running)
}

/// How many live helpers the agy processes `pids` hold, counted once per conversation they hold open (`agy_presence` +
/// [`subagents`] = [`crate::atrest::LiveSubagents`], the reader [`Live::work`] uses). Err when no pid is named, open
/// files do not read, no process holds a presence lock, or any held conversation's count is UNKNOWN.
pub(crate) fn agy_subagents(duty: &SeatsDuty, pids: &[i32]) -> Result<usize, String> {
    if pids.is_empty() {
        return Err("no process id names its live process".into());
    }
    let mut held: BTreeMap<String, i32> = BTreeMap::new();
    for &pid in pids {
        for session in crate::wake::relaunch::agy_presence(duty.proc_dir(), pid)?.into_keys() {
            held.entry(session).or_insert(pid);
        }
    }
    if held.is_empty() {
        return Err("no process of it holds a presence lock that names its conversation".into());
    }
    let mut total: usize = 0;
    for (session, pid) in held {
        let count = subagents(duty, i64::from(pid), &session)?;
        total = total.saturating_add(usize::try_from(count).unwrap_or(usize::MAX));
    }
    Ok(total)
}

/// How many live helpers the Devin processes `pids` hold, by the CLI's own store ([`devin_subagents`]). Err when no pid
/// is named, no store or census reads, no lock proves its conversation, or any count is UNKNOWN.
pub(crate) fn devin_helpers(duty: &SeatsDuty, record: &Map<String, Value>, pids: &[i32]) -> Result<usize, String> {
    if pids.is_empty() {
        return Err("no process id names its live process".into());
    }
    let running = devin_subagents(duty, record, pids)?;
    let mut total: usize = 0;
    for count in running.into_values() {
        total = total.saturating_add(usize::try_from(count).unwrap_or(usize::MAX));
    }
    Ok(total)
}

/// Every live seat's process memory (VmRSS + VmSwap over its own window) beside its family's ceiling, largest first: the
/// stack board's reading, by the bound's own readers. Err when the register or the process census did not read.
pub fn sizes(duty: &SeatsDuty, ceilings: &BTreeMap<String, i64>) -> Result<Vec<SeatMemory>, String> {
    let (live, records) = duty.live_seat_pids_and_shared_records()?.ok_or("the live seat census did not read complete")?;
    let census = duty.walk_census_cached();
    let proc = duty.proc_dir().to_string_lossy();
    let mut out: Vec<SeatMemory> = Vec::new();
    for seat in live.into_iter().filter(|(_, rows)| !rows.is_empty()).map(|(seat, _)| seat) {
        let Some(record) = records.get(&seat) else { continue };
        let family = crate::recipe::program_row(record).map_or("unknown", |f| f.name).to_owned();
        let pids = crate::health_read::mains_of(&census, &seat, record);
        let kb = if pids.is_empty() { None } else { pids.iter().map(|p| crate::health::memory_kb(*p, &proc)).sum::<Option<i64>>() };
        let ceiling_kb = ceilings.get(&family).copied();
        out.push(SeatMemory { seat, family, kb, ceiling_kb });
    }
    out.sort_by(|a, b| b.kb.cmp(&a.kb).then_with(|| a.seat.cmp(&b.seat)));
    Ok(out)
}

pub trait Readers: Send {
    fn enter_pass(&self) -> Option<crate::bodies::PassGuard<'_>> { None }
    /// Stat-cached seat record read (default delegates directly to `register.get_map`).
    fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        Ok(register.get_map(seat)?.map(Arc::new))
    }
    fn family(&self, record: &Map<String, Value>) -> Option<String>;
    fn mains(&self, seat: &str) -> Vec<i64>;
    /// Same as `mains`, reusing the already-read seat record instead of re-reading it from disk.
    fn mains_for(&self, seat: &str, _record: &Map<String, Value>) -> Vec<i64> {
        self.mains(seat)
    }
    /// Share the pass's vendor-comm set and state root so `Live` does not re-read all seat records inside `walk_census`.
    fn set_pass_context(&self, _vendored: BTreeSet<String>, _state_root: PathBuf) {}
    /// Stat-cached read of `seat-memory.json`.
    fn read_state_record(&self, path: &Path) -> Result<Option<Value>, String> {
        read_record(path)
    }
    /// Drop stale cache entries for seats no longer in the register and clear pass-local census.
    fn finish_pass(&self, _active_seats: &BTreeSet<String>) {}
    fn memory_kb(&self, pid: i64) -> Option<i64>;
    fn sessions(&self, record: &Map<String, Value>, pids: &[i64]) -> BTreeSet<String>;
    /// The process's identity: its starttime in clock ticks.
    fn starttime(&self, pid: i64) -> Option<u64>;
    /// The process's age on the boot clock, from its starttime.
    fn age_s(&self, starttime: Option<u64>) -> Option<f64>;
    /// (IDLE, ERRORED, BUSY ... or None, why): the session's turn for a door that stops the process.
    fn turn(&self, session: &str, now: f64, record: &Map<String, Value>) -> (Option<String>, String);
    /// (the newest edge of the session's hook record, why).
    fn last_edge(&self, session: &str, now: f64) -> (Option<f64>, String);
    /// What the process still holds that a relaunch would end: Ok(words), Err(why it did not read).
    fn work(&self, seat: &str, pid: i64, session: &str) -> Result<Vec<String>, String>;
    /// The seat state's listener word, or None when it does not read.
    fn listener(&self, seat: &str) -> Option<String>;
    /// The Devin conversation `pid` provably holds and its message nodes, None where no lock proves one.
    fn nodes(&self, _record: &Map<String, Value>, _pid: i64) -> Result<Option<(String, i64)>, String> { Ok(None) }
}

/// {family: KiB} from `<family>=<MB>` words (shared with the seat-health reader: `health::ceilings`).
pub fn ceilings(words: &[String]) -> BTreeMap<String, i64> {
    crate::health::ceilings(words)
}

pub struct Watch<R: Readers> {
    pub duty: Arc<SeatsDuty>,
    pub seams: Seams,
    pub readers: R,
    pub why: Option<String>,
    pub last: Map<String, Value>,
}

type Part = Map<String, Value>;

struct PassState {
    asked: Part,
    unchanged: Part,
    /// The clocks: {seat: {pid, starttime, session, since, seat_asked?, paged?, holds?}}, one per process over its ceiling.
    busy: Part,
    unchanged_max: i64,
    busy_page_s: f64,
    retry_s: f64,
}

/// What a seat is over its bound in: `kb` and `ceiling` of [`Over`] count it.
#[derive(Clone, Copy, PartialEq)]
enum Unit {
    /// KiB of its process, under `seats.memory_ceiling_mb`.
    Memory,
    /// Message nodes of its Devin conversation, under `seat.devin_resume_max_nodes`.
    Nodes,
}

impl Unit {
    /// A `seat.memory` row's two sizes in this unit (crate::memoryproj and fleetd-bones `SeatMemState` read them).
    fn sizes(self, size: i64, ceiling: i64) -> Value {
        match self {
            Unit::Memory => json!({"kb": size, "ceiling_kb": ceiling}),
            Unit::Nodes => json!({"nodes": size, "ceiling_nodes": ceiling}),
        }
    }
}

/// One seat's process over its ceiling, as a pass read it.
struct Over<'a> {
    unit: Unit,
    seat: &'a str,
    pid: i64,
    starttime: Option<u64>,
    kb: i64,
    ceiling: i64,
    now: f64,
}

impl Over<'_> {
    /// Its size against its bound, and the setting that says it.
    fn against(&self) -> String {
        match self.unit {
            Unit::Memory => format!("{} MB over {} MB ({CEILING_KEY})", self.kb / 1024, self.ceiling / 1024),
            Unit::Nodes => format!("{} message nodes over {} ({NODES_KEY})", self.kb, self.ceiling),
        }
    }

    /// One `seat.memory` event of it.
    fn event(&self, action: &str, session: Value, rc: Option<i32>, said: &str, work: &[String]) -> Emitted {
        let mut row = self.unit.sizes(self.kb, self.ceiling);
        for (key, value) in [("seat", json!(self.seat)), ("action", json!(action)), ("pid", json!(self.pid)), ("session", session),
                             ("rc", json!(rc)), ("said", json!(said)), ("work", json!(work))] {
            row[key] = value;
        }
        ("seat.memory".into(), format!("{}@{}@{}", self.seat, self.pid, self.now as i64), row)
    }
}

/// Whether a record entry (a clock or an ask) is of process `pid` started at `starttime`. A side with no starttime (an
/// older record, an unread one) is told by its pid alone.
fn same_process(entry: &Value, pid: i64, starttime: Option<u64>) -> bool {
    let born = entry.get("starttime").and_then(Value::as_u64);
    entry.get("pid").and_then(Value::as_i64) == Some(pid) && (born.is_none() || starttime.is_none() || born == starttime)
}

/// The words the seat itself is asked with.
fn rest_ask(o: &Over<'_>, since: f64) -> String {
    if o.unit == Unit::Nodes {
        return format!("[ACT] @{} your conversation holds {} message nodes, past {} ({NODES_KEY}), and has for {} minutes; your CLI \
                        redraws all of it, so its screen lags and burns CPU at rest. Commit and push what you have, write what the \
                        next conversation must know into your open rows, start no new helper, let your helpers end, and end your turn with nothing running. \
                        Fleet then starts your CLI on a FRESH conversation with your open rows in its first turn; it ends no turn, \
                        helper or tool call to do it. If you read this after that restart, nothing is owed.",
                       o.seat, o.kb, o.ceiling, ((o.now - since) / 60.0) as i64);
    }
    format!("[ACT] @{} your CLI process (pid {}) holds {} MB, over its ceiling of {} MB ({CEILING_KEY}), and has for {} minutes. \
             Commit and push what you have, start no new helper, let your helpers end, and end your turn with nothing running. Fleet then starts your CLI \
             again on this same conversation; it ends no turn, helper or tool call to do it. If you read this after that restart, \
             nothing is owed.",
            o.seat, o.pid, o.kb / 1024, o.ceiling / 1024, ((o.now - since) / 60.0) as i64)
}

fn f(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(0.0)
}

impl<R: Readers> Watch<R> {
    fn path(&self) -> PathBuf {
        self.duty.fleet_global().join(".state").join(RECORD)
    }

    /// ((asks in flight, unchanged counts, busy holds), existed on disk); a record written before a part has none.
    fn asked(&self) -> Result<((Part, Part, Part), bool), String> {
        let Some(doc) = self.readers.read_state_record(&self.path()).map_err(|e| format!("{RECORD} {e}"))? else {
            return Ok(((Part::new(), Part::new(), Part::new()), false));
        };
        let empty = json!({});
        let parts = [doc.get("seats"), Some(doc.get("unchanged").unwrap_or(&empty)), Some(doc.get("busy").unwrap_or(&empty))];
        let mut out = Vec::new();
        for part in parts {
            let map = part.and_then(Value::as_object).ok_or_else(|| format!("{RECORD} is not a seat-memory record"))?;
            out.push(map.iter().filter(|(_, e)| e.is_object()).map(|(k, v)| (k.clone(), v.clone())).collect::<Part>());
        }
        let busy = out.pop().unwrap_or_default();
        let unchanged = out.pop().unwrap_or_default();
        Ok(((out.pop().unwrap_or_default(), unchanged, busy), true))
    }

    fn paged(&self, unit: Unit, kind: &str, seat: &str, what: &str, said: &str) -> Result<bool, String> {
        let s = &self.seams.setting;
        let to = [text(s, "seats.integrator_seat"), text(s, "tasks.trunk_keeper.escalation_seat")].into_iter().find(|t| !t.is_empty());
        let (Some(tell), Some(to)) = (&self.seams.tell, to) else { return Ok(false) };
        let body = format!("[ACT] @{to} {seat} is over its {} and the memory bound is not relaunching it. It was {said}. \
                            `fleet q seat-memory` reads it.", if unit == Unit::Nodes { "conversation's node limit" } else { "memory ceiling" });
        Self::told(tell(&to, &body, &format!("bones/seat-memory/{kind}/{seat}/{what}")))
            .map_err(|why| format!("its page to {to} did not deliver ({why})"))
    }

    /// Whether a keyed row stands: written now, or by the key's earlier delivery.
    fn told(answer: Result<(), String>) -> Result<bool, String> {
        match answer {
            Err(why) if !why.starts_with(fleetd_bones::bnw::REUSED) => Err(why),
            _ => Ok(true),
        }
    }

    /// The seat is over its ceiling and this pass cannot relaunch it, for `why`: its process's clock runs (module doc, A
    /// SEAT THAT NEVER GOES IDLE). `holds`: the work of an idle seat, said once as its `busy` event. `acts`: one window on
    /// a proven conversation, which a relaunch could bring back; without it the seat is not asked and only the page is due.
    #[allow(clippy::too_many_arguments)] // one hold's words beside the pass they are said in
    fn waits(&self, o: &Over<'_>, session: Option<&str>, acts: bool, holds: Option<&[String]>, why: String, st: &mut PassState,
             out: &mut Vec<Emitted>) -> Value {
        let mut clock = st.busy.get(o.seat).filter(|c| same_process(c, o.pid, o.starttime)).cloned()
            .unwrap_or_else(|| json!({"pid": o.pid, "since": o.now}));
        if let Some(born) = o.starttime { clock["starttime"] = json!(born); }
        if let Some(session) = session { clock["session"] = json!(session); }
        let event = |action: &str, rc: Option<i32>, said: &str| -> Emitted { o.event(action, json!(clock.get("session")), rc, said, holds.unwrap_or_default()) };
        let since = f(clock.get("since"));
        let mut seat_asked = clock.get("seat_asked").and_then(Value::as_f64);
        let process = format!("{}-{}", o.pid, clock.get("starttime").map_or_else(String::new, Value::to_string));
        let mut why = why;
        let mut marks: Vec<(&str, Value)> = Vec::new();
        if holds.is_some() && clock.get("holds").is_none() {
            out.push(event("busy", None, &why));
            marks.push(("holds", json!(o.now)));
        }
        let throttled = st.asked.get(o.seat).is_some_and(|a| same_process(a, o.pid, o.starttime) && o.now - f(a.get("at")) < st.retry_s);
        if acts && seat_asked.is_none() && o.now - since >= st.busy_page_s {
            if let Some(tell) = &self.seams.tell {
                let words = rest_ask(o, since);
                match Self::told(tell(o.seat, &words, &format!("bones/seat-memory/rest/{}/{process}", o.seat))) {
                    Ok(_) => {
                        out.push(event("asked", None, "the seat was asked to commit, let its helpers end and end its turn"));
                        marks.push(("seat_asked", json!(o.now)));
                        seat_asked = Some(o.now); // its page is due a whole interval from here, however old the clock
                    }
                    Err(unsent) => why = format!("{why}; its ask to the seat did not deliver ({unsent})"),
                }
            }
        } else if acts && seat_asked.is_some() && !throttled {
            let line = self.ask_relaunch(o, session, st, out);
            why = format!("{why}; {line}");
        }
        // THE ASK PROMISED A RESTART (crate::relaunchqueue `QUIET_AT`). A queued one ends its own word; where the verb
        // refused and nothing is queued, this pass takes it back, once. Its lead has the page below.
        if let Some(asked_at) = seat_asked.filter(|_| clock.get("taken_back").is_none()) {
            let bound = num(&self.seams.setting, crate::relaunchqueue::PROMISE_S, 600.0);
            let refused = st.asked.get(o.seat).is_some_and(|a| same_process(a, o.pid, o.starttime) && a.get("rc").and_then(Value::as_i64).is_some_and(|rc| rc != 0));
            let queued = crate::relaunchqueue::read(self.duty.seat_register().records_dir(), o.seat).is_some();
            if bound > 0.0 && o.now - asked_at >= bound && refused && !queued {
                let words = format!("[ACT] @{} go on working: the restart you were asked to end your turn for was refused and is not queued, so fleet takes back its word; you owe it nothing.", o.seat);
                if self.seams.tell.as_ref().is_some_and(|tell| Self::told(tell(o.seat, &words, &format!("bones/seat-memory/taken-back/{}/{process}", o.seat))).is_ok()) {
                    out.push(event("taken-back", None, "the refused restart's word was taken back"));
                    marks.push(("taken_back", json!(o.now)));
                }
            }
        }
        // A second interval after the seat was asked, or after its ask was due and could not be made.
        if clock.get("paged").is_none() && o.now >= seat_asked.unwrap_or(since + st.busy_page_s) + st.busy_page_s {
            match self.paged(o.unit, "busy", o.seat, &process, &why) {
                Ok(true) => marks.push(("paged", json!(o.now))),
                Ok(false) => {}
                Err(unsent) => why = format!("{why}; {unsent}"),
            }
        }
        for (key, at) in marks { clock[key] = at; }
        st.busy.insert(o.seat.into(), clock);
        let mut read = o.unit.sizes(o.kb, o.ceiling);
        read["why"] = json!(why);
        read
    }

    /// Ask the relaunch of this process alone, and remember the ask for `bones.seat_memory.retry_s`. The verb decides: at a
    /// clean turn end it runs now, else it stands in the relaunch queue until one (crate::relaunchqueue).
    fn ask_relaunch(&self, o: &Over<'_>, session: Option<&str>, st: &mut PassState, out: &mut Vec<Emitted>) -> String {
        let why = format!("memory bound: {}", o.against());
        let args: Vec<String> = ["--expect-pid", &o.pid.to_string(), "--keep-rest", "--why", &why].iter().map(|s| (*s).to_owned()).collect();
        let (rc, line) = self.seams.relaunch(o.seat, &args);
        let accepted = rc.is_none_or(|rc| rc == 0);
        out.push(o.event(if accepted { "relaunch" } else { "refused" }, json!(session), rc, &line, &[]));
        let mut asked = o.unit.sizes(o.kb, o.ceiling);
        for (key, value) in [("pid", json!(o.pid)), ("starttime", json!(o.starttime)), ("session", json!(session)), ("at", json!(o.now)), ("rc", json!(rc))] {
            asked[key] = value;
        }
        st.asked.insert(o.seat.into(), asked);
        format!("relaunch {}: {line}", if accepted { "asked" } else { "refused" })
    }

    /// A Devin seat's conversation against `limit` message nodes: Some while it is past it (or does not read), and its clock
    /// runs. None under it, on a process whose conversation no lock proves, or with no one window; the memory ceiling then
    /// reads the seat as any other's.
    fn outgrown(&self, seat: &str, record: &Map<String, Value>, limit: i64, now: f64, st: &mut PassState, out: &mut Vec<Emitted>) -> Option<Value> {
        let pids = self.readers.mains_for(seat, record);
        let [pid] = pids[..] else { return None };
        let of_nodes = |e: &Value| e.get("ceiling_nodes").is_some();
        let (session, nodes) = match self.readers.nodes(record, pid) {
            Err(why) => return Some(json!({"why": format!("its message nodes did not read: {why}")})),
            Ok(None) => return None,
            Ok(Some(read)) => read,
        };
        if nodes <= limit {
            // Its clock and its ask end with the conversation they were of.
            for part in [&mut st.busy, &mut st.asked] {
                if part.get(seat).is_some_and(of_nodes) { part.remove(seat); }
            }
            return None;
        }
        let over = Over { unit: Unit::Nodes, seat, pid, starttime: self.readers.starttime(pid), kb: nodes, ceiling: limit, now };
        // The relaunch starts fresh for the session its record names; one that names another would only be resumed.
        let named = record.get("session").and_then(Value::as_str) == Some(session.as_str());
        let why = if named { format!("not relaunched yet: {}", over.against()) } else {
            format!("not relaunched: {}, and its record does not name its conversation {session}, so a relaunch would not leave it", over.against())
        };
        let read = self.waits(&over, Some(&session), named, None, why, st, out);
        if let Some(clock) = st.busy.get_mut(seat) { clock["ceiling_nodes"] = json!(limit); }
        Some(read)
    }

    #[allow(clippy::too_many_arguments)]
    fn one(&self, seat: &str, record: &Map<String, Value>, ceiling: i64, now: f64, idle_s: f64, st: &mut PassState,
           out: &mut Vec<Emitted>) -> Value {
        let pids: Vec<i64> = {
            let mut p = self.readers.mains_for(seat, record);
            p.sort_unstable();
            p.dedup();
            p
        };
        let readings: Vec<Option<i64>> = pids.iter().map(|p| self.readers.memory_kb(*p)).collect();
        if pids.is_empty() || readings.iter().any(Option::is_none) {
            let why = if pids.is_empty() { "no live process of it reads" } else { "its process status did not read" };
            return json!({"kb": null, "why": why});
        }
        let kb: i64 = readings.iter().flatten().sum();
        let under = kb < ceiling;
        if under {
            st.unchanged.remove(seat);
            st.busy.remove(seat);
        }
        if pids.len() != 1 {
            if under {
                return json!({"kb": kb, "why": "under its ceiling"});
            }
            // The clock is the largest window's: the process that grew.
            let pid = pids.iter().zip(&readings).max_by_key(|(_, kb)| **kb).map_or(pids[0], |(pid, _)| *pid);
            let over = Over { unit: Unit::Memory, seat, pid, starttime: self.readers.starttime(pid), kb, ceiling, now };
            return self.waits(&over, None, false, None, format!("{} windows of it run, so which one to relaunch is not told", pids.len()), st, out);
        }
        let pid = pids[0];
        let mut pending = st.asked.get(seat).cloned();
        let mut replaced = pending.as_ref().is_some_and(|p| p.get("pid").and_then(Value::as_i64) != Some(pid));
        if replaced && pending.as_ref().and_then(|p| p.get("rc")).is_some_and(|rc| !rc.is_null() && rc.as_i64() != Some(0)) {
            // A refusal throttles the measured process only; it has no after to look for.
            st.asked.remove(seat);
            (pending, replaced) = (None, false);
        }
        if under && !replaced {
            return json!({"kb": kb, "why": "under its ceiling"});
        }
        let identity = self.readers.starttime(pid);
        let over = Over { unit: Unit::Memory, seat, pid, starttime: identity, kb, ceiling, now };
        if let Some(p) = &pending {
            let at = f(p.get("at"));
            if p.get("pid").and_then(Value::as_i64) == Some(pid) && p.get("starttime").and_then(Value::as_u64) == identity && now - at < st.retry_s {
                let why = format!("relaunch asked {}s ago for this process (bones.seat_memory.retry_s)", (now - at) as i64);
                return self.waits(&over, None, true, None, why, st, out);
            }
        }
        let sessions = self.readers.sessions(record, &pids);
        if sessions.len() != 1 {
            let why = format!("its live conversation is not proven ({} held)", sessions.len());
            return if under { json!({"kb": kb, "why": why}) } else { self.waits(&over, None, false, None, why, st, out) };
        }
        let session = sessions.into_iter().next().unwrap_or_default();
        let mut stuck = st.unchanged.get(seat).cloned();
        if replaced && pending.as_ref().and_then(|p| p.get("session")).and_then(Value::as_str) == Some(session.as_str()) {
            let Some(age) = self.readers.age_s(identity) else {
                return json!({"kb": kb, "why": "its replacement process age did not read"});
            };
            let p = pending.clone().unwrap_or_default();
            if age <= FRESH_LOOKS * num(&self.seams.setting, LOOK_KEY, 300.0) {
                out.push(("seat.memory".into(), format!("{seat}@{}", p.get("pid").map_or_else(String::new, Value::to_string)),
                          json!({"seat": seat, "action": "recycled", "pid": p.get("pid"), "new_pid": pid, "before_kb": p.get("kb"),
                                 "after_kb": kb, "session": session, "asked_at": p.get("at"), "listener": self.readers.listener(seat)})));
                if !under {
                    let same = stuck.as_ref().and_then(|s| s.get("session")).and_then(Value::as_str) == Some(session.as_str());
                    let count = if same { stuck.as_ref().and_then(|s| s.get("count")).and_then(Value::as_i64).unwrap_or(0) } else { 0 } + 1;
                    let entry = json!({"session": session, "after_kb": kb, "at": now, "count": count});
                    st.unchanged.insert(seat.into(), entry.clone());
                    stuck = Some(entry);
                }
            }
        }
        if replaced {
            st.asked.remove(seat);
        }
        if under {
            return json!({"kb": kb, "why": "under its ceiling"});
        }
        let stuck_session = stuck.as_ref().and_then(|s| s.get("session")).and_then(Value::as_str).map(str::to_owned);
        if stuck.is_some() && stuck_session.as_deref() != Some(session.as_str()) {
            st.unchanged.remove(seat); // another conversation is another condition: its fresh size is not known
        } else if let Some(s) = stuck.as_ref().filter(|s| s.get("count").and_then(Value::as_i64).unwrap_or(0) >= st.unchanged_max) {
            let count = s.get("count").and_then(Value::as_i64).unwrap_or(0);
            let after = s.get("after_kb").and_then(Value::as_i64).unwrap_or(0);
            let said = format!("not relaunched again: its last {count} relaunch(es) in a row left it over its ceiling, a fresh process of \
                                this conversation holding {} MB over {} MB ({CEILING_KEY}), so a relaunch does not end the condition it is \
                                asked for ({UNCHANGED_KEY} {}). It is asked again once it reads under its ceiling: raise its family's word \
                                above what a fresh process holds, or move it to a smaller conversation",
                               after / 1024, ceiling / 1024, st.unchanged_max);
            let mut entry = s.clone();
            if entry.get("told").is_none() {
                entry["told"] = json!(now);
                out.push(("seat.memory".into(), format!("{seat}@{pid}@{}", now as i64),
                          json!({"seat": seat, "action": "held", "pid": pid, "kb": kb, "ceiling_kb": ceiling, "session": session,
                                 "after_kb": after, "count": count, "said": said})));
            }
            let mut why = said.clone();
            if entry.get("paged").is_none() {
                match self.paged(Unit::Memory, "held", seat, &session, &said) {
                    Ok(true) => entry["paged"] = json!(now),
                    Ok(false) => {}
                    Err(unsent) => why = format!("{said}; {unsent}"),
                }
            }
            st.unchanged.insert(seat.into(), entry);
            return json!({"kb": kb, "why": why});
        }
        let (turn, turn_why) = self.readers.turn(&session, now, record);
        if !matches!(turn.as_deref(), Some("IDLE" | "ERRORED")) {
            let why = if turn_why.is_empty() { turn.unwrap_or_else(|| "its turn does not read".into()) } else { turn_why };
            return self.waits(&over, Some(&session), true, None, format!("not idle: {why}"), st, out);
        }
        let (edge, edge_why) = self.readers.last_edge(&session, now);
        let Some(edge) = edge else {
            return self.waits(&over, Some(&session), true, None, format!("its last edge does not date: {edge_why}"), st, out);
        };
        if now - edge < idle_s {
            let why = format!("idle only {}s (bones.seat_memory.idle_s {})", (now - edge) as i64, idle_s as i64);
            return self.waits(&over, Some(&session), true, None, why, st, out);
        }
        let work = self.readers.work(seat, pid, &session);
        if work.as_ref().map_or(true, |w| !w.is_empty()) {
            let holds = match &work {
                Ok(what) => what.join("; "),
                Err(unread) => format!("work that did not read ({unread}), and unread is not proven none"),
            };
            let said = format!("not relaunched: it holds {} MB over {} MB ({CEILING_KEY}) and its turn has ended, but its process still holds \
                                {holds}. A relaunch stops the process and would end that; it is asked once the process holds none",
                               kb / 1024, ceiling / 1024);
            return self.waits(&over, Some(&session), true, Some(work.as_deref().unwrap_or_default()), said, st, out);
        }
        json!({"kb": kb, "why": self.ask_relaunch(&over, Some(&session), st, out)})
    }
}

/// A seat, its record, its family and that family's memory ceiling, None where only its nodes are bounded.
type MemCandidate = (String, Arc<Map<String, Value>>, Option<String>, Option<i64>);

impl<R: Readers> Pass for Watch<R> {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        let s = self.seams.setting.clone();
        if !on(&s, "bones.seat_memory.enabled") {
            self.why = None;
            return Vec::new();
        }
        let bound = ceilings(&words(&s, CEILING_KEY));
        let limit = num(&s, NODES_KEY, 0.0) as i64;
        if bound.is_empty() && limit <= 0 {
            self.why = Some(format!("{CEILING_KEY} names no family and {NODES_KEY} is off"));
            return Vec::new();
        }
        let ((asked, unchanged, busy), record_existed) = match self.asked() {
            Ok(parts) => parts,
            Err(why) => {
                self.why = Some(why);
                return Vec::new();
            }
        };
        self.why = None;
        let initial_asked = asked.clone();
        let initial_unchanged = unchanged.clone();
        let initial_busy = busy.clone();
        let mut st = PassState { asked, unchanged, busy, unchanged_max: num(&s, UNCHANGED_KEY, 1.0) as i64,
                                 busy_page_s: num(&s, BUSY_PAGE_KEY, 1800.0),
                                 retry_s: num(&s, "bones.seat_memory.retry_s", 3600.0) };
        let idle_s = num(&s, "bones.seat_memory.idle_s", 120.0);
        let register = self.duty.seat_register();
        let names = match register.names() {
            Ok(n) => n,
            Err(e) => {
                self.why = Some(format!("the seat register did not read: {e}"));
                return Vec::new();
            }
        };
        let state_root = register
            .records_dir()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.duty.fleet_global().to_path_buf());
        let mut active_seats: BTreeSet<String> = BTreeSet::new();
        let mut vendored: BTreeSet<String> = BTreeSet::new();
        let mut candidates: Vec<MemCandidate> = Vec::new();
        for seat in names {
            active_seats.insert(seat.clone());
            // One unreadable record is no reason to skip the others.
            let Ok(Some(record)) = self.readers.seat_record(&register, &seat) else { continue };
            vendored.extend(crate::census::vendor_names(&record));
            if record.get("error").is_some_and(|v| !v.is_null()) {
                continue;
            }
            let family = self.readers.family(&record);
            let ceiling = family.as_ref().and_then(|f| bound.get(f)).copied();
            if ceiling.is_none() && !(limit > 0 && family.as_deref() == Some("devin")) { continue }
            candidates.push((seat, record, family, ceiling));
        }

        self.readers.set_pass_context(vendored, state_root);
        let (mut out, mut seen) = (Vec::new(), Map::new());
        let _pass = self.readers.enter_pass();
        for (seat, record, family, ceiling) in candidates {
            let outgrown = (limit > 0 && family.as_deref() == Some("devin")).then(|| self.outgrown(&seat, &record, limit, now, &mut st, &mut out)).flatten();
            let mut got = match (outgrown, ceiling) {
                (Some(got), _) => got,
                (None, None) => continue,
                (None, Some(ceiling)) => {
                    let mut got = self.one(&seat, &record, ceiling, now, idle_s, &mut st, &mut out);
                    got["ceiling_kb"] = json!(ceiling);
                    got
                }
            };
            got["family"] = json!(family);
            seen.insert(seat, got);
        }
        drop(_pass);
        self.readers.finish_pass(&active_seats);
        st.busy.retain(|seat, _| active_seats.contains(seat)); // a clock of a seat no longer in the register is of nobody

        let state_unchanged = st.asked == initial_asked && st.unchanged == initial_unchanged && st.busy == initial_busy;
        let empty = st.asked.is_empty() && st.unchanged.is_empty() && st.busy.is_empty();
        if !(state_unchanged && (record_existed || empty)) && !(empty && !record_existed) {
            let doc = json!({"v": 1, "seats": st.asked, "unchanged": st.unchanged, "busy": st.busy});
            if let Err(e) = write_record(&self.path(), &doc) {
                self.why = Some(format!("{RECORD} not written ({e})"));
            }
        }
        self.last = Map::from_iter([("at".to_owned(), json!(now)), ("seats".to_owned(), Value::Object(seen))]);
        out
    }

    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}

pub struct Live {
    pub duty: Arc<SeatsDuty>,
    census: crate::bodies::PassCensus,
    cache: SeatPassCache,
}

impl Live {
    pub fn new(duty: Arc<SeatsDuty>) -> Self {
        Self { duty, census: Default::default(), cache: SeatPassCache::default() }
    }

    fn rows(&self, seat: &str) -> Vec<crate::census::Row> {
        self.cache.with_census(&self.duty, &self.census, |c| {
            c.rows.iter().filter(|r| r.seat.as_deref() == Some(seat)).cloned().collect()
        })
    }

    fn proc(&self) -> PathBuf {
        self.duty.proc_dir().to_path_buf()
    }
}

fn subagents(duty: &SeatsDuty, pid: i64, session: &str) -> Result<u64, String> {
    let held = i32::try_from(pid).map_err(|_| format!("{pid} is no process id"))?;
    let mut locks = crate::wake::relaunch::agy_presence(duty.proc_dir(), held)?;
    let Some(root) = locks.remove(session).and_then(|roots| roots.into_iter().next()) else { return Ok(0) };
    let path = root.join("brain").join(session).join(".system_generated/logs/transcript.jsonl");
    let meta = std::fs::metadata(&path).map_err(|err| format!("its subagent transcript did not read ({err})"))?;
    if !meta.is_file() {
        return Err("its subagent transcript is not a file".into());
    }
    let how = |why: String| format!("its subagents could not be counted ({why})");
    let (live, budget) = duty.rest_child_census().map_err(how)?;
    live(session, &path.to_string_lossy(), budget).map_err(how)
}

impl Readers for Live {
    fn enter_pass(&self) -> Option<crate::bodies::PassGuard<'_>> {
        self.cache.clear_census();
        Some(self.census.enter())
    }

    fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        self.cache.seat_record(register, seat)
    }

    fn family(&self, record: &Map<String, Value>) -> Option<String> {
        crate::recipe::program_row(record).map(|f| f.name.to_owned())
    }

    fn mains(&self, seat: &str) -> Vec<i64> {
        let Ok(Some(record)) = self.duty.seat_register().get(seat) else { return Vec::new() };
        crate::lifecycle::own_window(&record, &self.census.seat_process_rows(&self.duty, seat)).unwrap_or_default()
    }

    fn mains_for(&self, seat: &str, record: &Map<String, Value>) -> Vec<i64> {
        self.cache.mains_over(&self.duty, &self.census, seat, record)
    }

    fn set_pass_context(&self, vendored: BTreeSet<String>, state_root: PathBuf) {
        self.cache.set_pass_context(vendored, state_root);
    }

    fn read_state_record(&self, path: &Path) -> Result<Option<Value>, String> {
        self.cache.state_record(RECORD, path)
    }

    fn finish_pass(&self, active_seats: &BTreeSet<String>) {
        self.cache.finish_pass(active_seats);
    }

    fn memory_kb(&self, pid: i64) -> Option<i64> {
        crate::health::memory_kb(pid, &self.proc().to_string_lossy())
    }

    fn sessions(&self, record: &Map<String, Value>, pids: &[i64]) -> BTreeSet<String> {
        let agy = crate::recipe::program_row(record).map(|f| f.name) == Some("agy");
        if agy {
            return pids.iter().filter_map(|p| i32::try_from(*p).ok())
                .flat_map(|p| crate::wake::relaunch::agy_all_held_sessions(&self.proc(), p)).collect();
        }
        let seat = record.get("seat").and_then(Value::as_str).unwrap_or("");
        self.rows(seat).into_iter().filter(|r| pids.contains(&i64::from(r.pid))).filter_map(|r| r.session).collect()
    }

    fn starttime(&self, pid: i64) -> Option<u64> {
        self.cache.with_census(&self.duty, &self.census, |c| c.rows.iter().find(|r| i64::from(r.pid) == pid).map(|r| r.starttime))
    }

    fn age_s(&self, starttime: Option<u64>) -> Option<f64> {
        let ticks = starttime? as f64;
        // fail-open-allow: an unread uptime is None, and the caller holds on it ("its replacement process age did not read").
        let up = std::fs::read_to_string(self.proc().join("uptime")).ok()?;
        let up: f64 = up.split_whitespace().next()?.parse().ok()?;
        let age = up - ticks / 100.0;
        (age >= 0.0).then_some(age)
    }

    fn turn(&self, session: &str, now: f64, record: &Map<String, Value>) -> (Option<String>, String) {
        let (state, why) = crate::atrest::session_turn(&self.duty, session, now, record);
        (state.map(str::to_owned), why)
    }

    fn last_edge(&self, session: &str, now: f64) -> (Option<f64>, String) {
        crate::gather::last_edge(self.duty.global(), session, now)
    }

    fn work(&self, _seat: &str, pid: i64, session: &str) -> Result<Vec<String>, String> {
        held_work(&self.duty, pid, session)
    }

    fn listener(&self, _seat: &str) -> Option<String> {
        None
    }

    fn nodes(&self, record: &Map<String, Value>, pid: i64) -> Result<Option<(String, i64)>, String> {
        // One count over the store's own session index (28 ms at 70,000 nodes), kept until the store moves.
        let held = i32::try_from(pid).ok().and_then(|pid| crate::devinstore::locked_session(record, &self.proc(), pid));
        held.map(|session| crate::devinstore::session_nodes(record, &session).map(|n| (session, n))).transpose()
    }
}

/// The Tick of a watch whose pass leaves, in the projection's `state`, the seats it read at or over their ceiling and why
/// it did not relaunch each (`Watch.last`; divergence `seat-memory-query-reads-its-record-after-a-restart`). Its events
/// reach the projection through the kernel, which folds them (crate::memoryproj).
struct Reading<R: Readers> {
    tick: Tick<Watch<R>>,
    state: Arc<Mutex<SeatMemState>>,
}

impl<R: Readers> fleetd_bones::clock::Body for Reading<R> {
    fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        let outcome = fleetd_bones::clock::Body::run(&mut self.tick, ctx);
        let last = &self.tick.pass.last;
        if let Some(at) = last.get("at").and_then(Value::as_f64) {
            let over = last.get("seats").and_then(Value::as_object).into_iter().flatten()
                .filter(|(_, d)| d.get("nodes").is_some() || matches!((d.get("kb").and_then(Value::as_i64), d.get("ceiling_kb").and_then(Value::as_i64)),
                                          (Some(kb), Some(ceiling)) if kb >= ceiling))
                .map(|(seat, d)| (seat.clone(), d.clone()))
                .collect();
            hold(&self.state).set_now(at, over);
        }
        outcome
    }
}

/// The clock mount of a watch reading into `state`: at start, then every `bones.seat_memory.look_s`.
pub fn mount_of<R: Readers + 'static>(watch: Watch<R>, state: Arc<Mutex<SeatMemState>>) -> Mount {
    let setting = watch.seams.setting.clone();
    Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "seats relaunched at idle for passing their family's memory ceiling".into(),
        body: Box::new(Reading {
            tick: Tick { pass: watch, setting, look_key: LOOK_KEY, look_default: 300.0, fold: Box::new(|_: &str, _: f64, _: &Value| {}) },
            state,
        }),
    }
}

pub fn mount_watch<R: Readers + 'static>(bones: &Bones, watch: Watch<R>) -> Result<(), String> {
    let state = Arc::new(Mutex::new(SeatMemState::default()));
    let record = watch.path();
    bones.mount(TICK, mount_of(watch, Arc::clone(&state)))?;
    crate::memoryproj::mount(bones, state, record)
}

pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    let readers = Live::new(Arc::clone(&duty));
    mount_watch(bones, Watch { duty, seams, readers, why: None, last: Map::new() })
}

#[cfg(test)]
mod turn_reader_tests {
    use super::*;

    #[test]
    fn seatmem_turn_and_last_edge_read_the_seat_hook_record() {
        let dir = std::env::temp_dir().join(format!("g5-seatmem-turn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let state = global.join("fleetd-front");
        std::fs::create_dir_all(&state).unwrap();
        let duty = Arc::new(SeatsDuty::new(&global, &state, None));
        let live = Live::new(Arc::clone(&duty));
        let now = 1_700_000_000.0;
        let session = "sess-turn-1";
        let record = json!({"seat": "t1", "harness": "codex"});
        let record = record.as_object().unwrap();

        let (edge, why) = live.last_edge(session, now);
        assert_eq!(edge, None, "no hook record dates no edge: {why}");
        assert!(why.contains("no hook record") || why.contains("does not read") || !why.is_empty(), "{why}");

        let path = crate::gather::counters_path(&global, session);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, json!({"call-at": now - 30.0, "turn-opened-at": now - 60.0, "turn-ended-at": now - 10.0}).to_string()).unwrap();

        let (edge, why) = live.last_edge(session, now);
        assert_eq!(edge, Some(now - 10.0), "the newest edge is the turn end: {why}");
        let (turn, turn_why) = live.turn(session, now, record);
        assert_eq!(turn.as_deref(), Some("IDLE"), "a turn ended after its last call reads IDLE: {turn_why}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
