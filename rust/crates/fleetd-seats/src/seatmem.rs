//! A seat CLI's memory, bounded, on the kernel's clock (gen3 fleetd/bones/seatmem.py, mounted at :401 as
//! `Tick("seat-memory", bones.seat_memory.look_s)`, and the `seat-memory` projection).
//!
//! THE CLASS (11-27, row 73ed29402165). The Antigravity CLI (`agy`) grows with uptime: at 11:03Z the hub had 36 of 40 GB of
//! swap in use. A relaunch onto the same conversation frees all of it, so the bound is a relaunch, never a kill.
//!
//! THE RULE, one pass every `bones.seat_memory.look_s`, for each registered seat whose family has a word in
//! `seats.memory_ceiling_mb`: its own window's VmRSS + VmSwap (`memory`), the ONE conversation its process holds
//! (`session`), its hook record IDLE or ERRORED for `bones.seat_memory.idle_s` (`idle`), and nothing its process still
//! holds (`busy`: an open tool call or a live subagent, an unread answer being no proof of none). Over its ceiling and
//! idle and holding nothing, `relaunch(seat, --expect-pid PID, --keep-rest, --why ...)`; one ask per process (pid and
//! starttime) per `bones.seat_memory.retry_s`; the replacement's first reading within FRESH_LOOKS look intervals of its
//! birth is the `recycled` verdict, and a fresh process still over its ceiling counts toward `bones.seat_memory.unchanged_max`
//! relaunches in a row, past which the bound `held`s and pages once. A seat held `busy` for
//! `bones.seat_memory.busy_page_s` pages the integrator seat (`seats.integrator_seat`, else
//! `tasks.trunk_keeper.escalation_seat`) once. Every ask, refusal, recycle and hold is a `seat.memory` event; the record
//! `<fleet global>/.state/seat-memory.json` keeps the asks, the unchanged counts and the busy holds across restarts.
//!
//! WHAT GEN5 READS (`Live`): the process census's rows under the seat and its own window (`lifecycle::own_window`), each
//! pid's `/proc` status and starttime, the conversation an agy process holds open (its `presence/<id>.lock`) or the
//! hook-filed session of any other harness, the hook-record turn reader (gen3 `state.session_turn`, `last_turn`;
//! [`crate::atrest::session_turn`] and [`crate::gather::last_edge`]), and what the process still holds (`Live::work`):
//! its open calls ([`crate::gather::open_calls`], gen3 `proctree.open_calls`) and the live subagents of the agy
//! conversation it holds (duty 10's census bound as [`crate::atrest::LiveSubagents`], gen3 `hooks/subagents.live`). Each
//! unread answer is UNKNOWN, which gen3's own rule turns into a wait or a busy hold, never an act; the pass's `last` says
//! which, and a page that did not deliver is named there too.

use crate::bodies::{num, on, read_record, text, words, write_record, Emitted, Pass, Seams, Tick};
use crate::health_read::SeatPassCache;
use crate::SeatsDuty;
use fleetd_bones::clock::{hold, Mount};
use fleetd_bones::seat_passes::SeatMemState;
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

/// What a pass reads of the machine, one seat at a time (gen3 `Watch`'s injected readers).
pub trait Readers: Send {
    fn enter_pass(&self) -> Option<crate::bodies::PassGuard<'_>> { None }
    /// Stat-cached seat record read (default delegates directly to `register.get_map`).
    fn seat_record(&self, register: &crate::record::Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        Ok(register.get_map(seat)?.map(Arc::new))
    }
    /// The family row's name (gen3 `harnesses.family_of(record).name`).
    fn family(&self, record: &Map<String, Value>) -> Option<String>;
    /// The pids of the seat's own window (gen3 `proctree.own_window` over `procs.for_seat`).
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
    /// The conversations those processes provably hold (gen3 `harnesses.live_sessions`).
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
    busy: Part,
    unchanged_max: i64,
    busy_page_s: f64,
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

    /// Page the hold once (gen3 `_paged` :185-195 bound by `mount` :388-400): Ok(true) when the row is written, or when
    /// the key already holds one (gen3's `Reused`, kernel.py :396-399: the text carries the live size, so a retry's words
    /// differ from the row a pass before wrote); Ok(false) when no seat or no delivery is bound; Err(why) when it did not
    /// deliver, which the pass names and the next pass tries again. The key names the hold, the seat and its conversation.
    fn paged(&self, kind: &str, seat: &str, session: &str, said: &str) -> Result<bool, String> {
        let s = &self.seams.setting;
        let to = [text(s, "seats.integrator_seat"), text(s, "tasks.trunk_keeper.escalation_seat")].into_iter().find(|t| !t.is_empty());
        let (Some(tell), Some(to)) = (&self.seams.tell, to) else { return Ok(false) };
        let body = format!("[ACT] @{to} {seat} is over its memory ceiling and the memory bound is not relaunching it. It was {said}. \
                            `fleet q seat-memory` reads it.");
        match tell(&to, &body, &format!("bones/seat-memory/{kind}/{seat}/{session}")) {
            Ok(()) => Ok(true),
            Err(why) if why.starts_with(fleetd_bones::bnw::REUSED) => Ok(true),
            Err(why) => Err(format!("its page to {to} did not deliver ({why})")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn one(&self, seat: &str, record: &Map<String, Value>, ceiling: i64, now: f64, idle_s: f64, retry_s: f64, st: &mut PassState,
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
            let why = if under { "under its ceiling".to_owned() } else { format!("{} windows of it run, so which one to relaunch is not told", pids.len()) };
            return json!({"kb": kb, "why": why});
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
        if let Some(p) = &pending {
            let at = f(p.get("at"));
            if p.get("pid").and_then(Value::as_i64) == Some(pid) && p.get("starttime").and_then(Value::as_u64) == identity && now - at < retry_s {
                return json!({"kb": kb, "why": format!("relaunch asked {}s ago for this process (bones.seat_memory.retry_s)", (now - at) as i64)});
            }
        }
        let sessions = self.readers.sessions(record, &pids);
        if sessions.len() != 1 {
            return json!({"kb": kb, "why": format!("its live conversation is not proven ({} held)", sessions.len())});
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
                match self.paged("held", seat, &session, &said) {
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
            return json!({"kb": kb, "why": format!("not idle: {why}")});
        }
        let (edge, edge_why) = self.readers.last_edge(&session, now);
        let Some(edge) = edge else {
            return json!({"kb": kb, "why": format!("its last edge does not date: {edge_why}")});
        };
        if now - edge < idle_s {
            return json!({"kb": kb, "why": format!("idle only {}s (bones.seat_memory.idle_s {})", (now - edge) as i64, idle_s as i64)});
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
            let held = st.busy.get(seat).cloned();
            let same = held.as_ref().is_some_and(|h| h.get("pid").and_then(Value::as_i64) == Some(pid)
                && h.get("session").and_then(Value::as_str) == Some(session.as_str()));
            let mut held = if same { held.unwrap_or_default() } else {
                out.push(("seat.memory".into(), format!("{seat}@{pid}@{}", now as i64),
                          json!({"seat": seat, "action": "busy", "pid": pid, "kb": kb, "ceiling_kb": ceiling, "session": session,
                                 "work": work.clone().unwrap_or_default(), "said": said})));
                json!({"pid": pid, "session": session, "since": now})
            };
            let since = held.get("since").and_then(Value::as_f64).unwrap_or(now);
            let mut why = said.clone();
            if now - since >= st.busy_page_s && held.get("paged").is_none() {
                match self.paged("busy", seat, &session, &said) {
                    Ok(true) => held["paged"] = json!(now),
                    Ok(false) => {}
                    Err(unsent) => why = format!("{said}; {unsent}"),
                }
            }
            st.busy.insert(seat.into(), held);
            return json!({"kb": kb, "why": why});
        }
        st.busy.remove(seat);
        let why = format!("memory bound: {} MB over {} MB (seats.memory_ceiling_mb)", kb / 1024, ceiling / 1024);
        let args: Vec<String> = ["--expect-pid", &pid.to_string(), "--keep-rest", "--why", &why].iter().map(|s| (*s).to_owned()).collect();
        let (rc, line) = self.seams.relaunch(seat, &args);
        let accepted = rc.is_none_or(|rc| rc == 0);
        out.push(("seat.memory".into(), format!("{seat}@{pid}@{}", now as i64),
                  json!({"seat": seat, "action": if accepted { "relaunch" } else { "refused" }, "pid": pid, "kb": kb, "ceiling_kb": ceiling,
                         "session": session, "rc": rc, "said": line})));
        st.asked.insert(seat.into(), json!({"pid": pid, "starttime": identity, "kb": kb, "session": session, "at": now, "rc": rc}));
        json!({"kb": kb, "why": format!("relaunch {}: {line}", if accepted { "asked" } else { "refused" })})
    }
}

type MemCandidate = (String, Arc<Map<String, Value>>, Option<String>, i64);

impl<R: Readers> Pass for Watch<R> {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        let s = self.seams.setting.clone();
        if !on(&s, "bones.seat_memory.enabled") {
            self.why = None;
            return Vec::new();
        }
        let bound = ceilings(&words(&s, CEILING_KEY));
        if bound.is_empty() {
            self.why = Some(format!("{CEILING_KEY} names no family"));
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
                                 busy_page_s: num(&s, BUSY_PAGE_KEY, 1800.0) };
        let (idle_s, retry_s) = (num(&s, "bones.seat_memory.idle_s", 120.0), num(&s, "bones.seat_memory.retry_s", 3600.0));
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
            let Some(&ceiling) = family.as_ref().and_then(|f| bound.get(f)) else { continue };
            candidates.push((seat, record, family, ceiling));
        }

        self.readers.set_pass_context(vendored, state_root);
        let (mut out, mut seen) = (Vec::new(), Map::new());
        let _pass = self.readers.enter_pass();
        for (seat, record, family, ceiling) in candidates {
            let mut got = self.one(&seat, &record, ceiling, now, idle_s, retry_s, &mut st, &mut out);
            got["family"] = json!(family);
            got["ceiling_kb"] = json!(ceiling);
            seen.insert(seat, got);
        }
        drop(_pass);
        self.readers.finish_pass(&active_seats);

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

/// The machine as gen5 reads it (module doc, WHAT GEN5 READS).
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

    /// gen3 seatmem.py `Watch._subagents` (:166-183): the live subagents of the agy conversation `session` that `pid`
    /// holds open (its `<root>/presence/<id>.lock`, gen3 vendorctx.py `AGY_PRESENCE` :48 read by `held_paths` :182-202),
    /// counted by duty 10's census over that conversation's transcript (gen3 hooks/subagents.py `live` :1271, bound as
    /// [`crate::atrest::LiveSubagents`] under `seats.turn_count_budget_s`). 0 where the process holds no agy conversation of
    /// this session or its transcript is no file: a Claude or Devin seat's children are the turn reader's own proof.
    fn subagents(&self, pid: i64, session: &str) -> Result<u64, String> {
        let fds = self.proc().join(pid.to_string()).join("fd");
        // fail-open-allow: gen3 held_paths skips a pid whose fds do not list, so its count is 0, as gen3's
        let mut roots: Vec<PathBuf> = std::fs::read_dir(&fds).into_iter().flatten().flatten()
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .filter_map(|target| {
                let id = target.file_name()?.to_str()?.strip_suffix(".lock")?;
                let dir = target.parent()?;
                let presence = id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
                    && dir.file_name().is_some_and(|n| n == "presence");
                (presence && id == session).then(|| dir.parent().map(Path::to_path_buf)).flatten()
            })
            .collect();
        roots.sort();
        let Some(root) = roots.first() else { return Ok(0) };
        let path = root.join("brain").join(session).join(".system_generated/logs/transcript.jsonl");
        if !path.is_file() {
            return Ok(0);
        }
        let how = |why: String| format!("its subagents could not be counted ({why})");
        let (live, budget) = self.duty.rest_child_census().map_err(how)?;
        live(session, &path.to_string_lossy(), budget).map_err(how)
    }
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
        crate::recipe::family_of(record).map(|f| f.name.to_owned())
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
        let agy = crate::recipe::family_of(record).map(|f| f.name) == Some("agy");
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
        // gen3 `state.session_turn` (the reader a door that stops the process asks): the hook turn plus the live
        // subagent census (`crate::atrest::session_turn`).
        let (state, why) = crate::atrest::session_turn(&self.duty, session, now, record);
        (state.map(str::to_owned), why)
    }

    fn last_edge(&self, session: &str, now: f64) -> (Option<f64>, String) {
        // gen3 `state.last_turn`: the newest edge (call, turn start, turn end) of the seat's own hook record.
        crate::gather::last_edge(self.duty.global(), session, now)
    }

    fn work(&self, _seat: &str, pid: i64, session: &str) -> Result<Vec<String>, String> {
        // gen3 seatmem.py `Watch._work` (:151-164): the process's own open calls, then the live subagents of the agy
        // conversation it holds; either unread is unproven, never empty.
        let calls = crate::gather::open_calls(&self.proc(), pid).ok_or("its process tree did not list")?;
        let mut what: Vec<String> = calls.into_iter().map(|(call, line)| format!("tool call pid {call} ({line})")).collect();
        let count = self.subagents(pid, session)?;
        if count > 0 {
            what.push(format!("{count} live subagent(s)"));
        }
        Ok(what)
    }

    fn listener(&self, _seat: &str) -> Option<String> {
        None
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
                .filter(|(_, d)| matches!((d.get("kb").and_then(Value::as_i64), d.get("ceiling_kb").and_then(Value::as_i64)),
                                          (Some(kb), Some(ceiling)) if kb >= ceiling))
                .map(|(seat, d)| (seat.clone(), json!({"kb": d.get("kb"), "ceiling_kb": d.get("ceiling_kb"), "why": d.get("why")})))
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

/// Mount the memory bound's Tick over `watch` and `fleet q seat-memory` (crate::memoryproj) over one state: gen3
/// seatmem.py `mount` (:388-404), which registers both, plus the projection's start fold of the bound's record.
pub fn mount_watch<R: Readers + 'static>(bones: &Bones, watch: Watch<R>) -> Result<(), String> {
    let state = Arc::new(Mutex::new(SeatMemState::default()));
    let record = watch.path();
    bones.mount(TICK, mount_of(watch, Arc::clone(&state)))?;
    crate::memoryproj::mount(bones, state, record)
}

/// Mount the memory bound and its projection over the machine as gen5 reads it ([`Live`]).
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    let readers = Live::new(Arc::clone(&duty));
    mount_watch(bones, Watch { duty, seams, readers, why: None, last: Map::new() })
}

#[cfg(test)]
mod turn_reader_tests {
    use super::*;

    /// gen3 `state.session_turn` / `state.last_turn` are read, not stubbed: a seat's own hook record (a turn ended 10s
    /// ago after a call) reads IDLE for `turn` and dates its newest edge for `last_edge`; a record that does not read is
    /// UNKNOWN (None with a why), never "no turn ever".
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

#[cfg(test)]
mod pass_census_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn seatmem_live_tick_walks_census_once_across_all_seats() {
        let dir = std::env::temp_dir().join(format!("g5-seatmem-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        let state = global.join("fleetd-front");
        let seats_dir = state.join("seats");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::create_dir_all(&seats_dir).unwrap();
        for i in 0..8 {
            let seat = format!("mem-seat-{i:02}");
            let rec = json!({"seat": seat, "family": "agy", "agent_cmd": "/usr/bin/agy"});
            std::fs::write(seats_dir.join(format!("{seat}.json")), rec.to_string()).unwrap();
        }
        let walks = Arc::new(AtomicUsize::new(0));
        let walks_c = Arc::clone(&walks);
        let duty = Arc::new(SeatsDuty::new(&global, &state, None).with_runtime(
            dir.clone(),
            Arc::new(move |_| {
                walks_c.fetch_add(1, Ordering::SeqCst);
                crate::census::Census::default()
            }),
            Arc::new(|| Ok(Vec::new())),
        ));
        let seams = Seams {
            setting: Arc::new(|k| match k {
                "bones.seat_memory.enabled" => json!(true),
                CEILING_KEY => json!(["agy=4096"]),
                _ => Value::Null,
            }),
            relaunch: Some(Arc::new(|_, _| (Some(0), "ok".into()))),
            tell: None,
            rows: None,
        };
        let mut watch = Watch {
            duty: Arc::clone(&duty),
            seams,
            readers: Live::new(duty),
            why: None,
            last: Map::new(),
        };
        let _ = watch.tick(1000.0);
        assert_eq!(walks.load(Ordering::SeqCst), 1, "8 seats in one seatmem tick must share ONE census walk");
        let _ = watch.tick(2000.0);
        assert_eq!(walks.load(Ordering::SeqCst), 2, "next tick must walk a fresh census once");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
