//! The duty-5 latch trio (gen3 `fleetd/bones/latch.py` `mount`): the `timer:kernel:source:latch` poller emitting
//! `seat.latched`/`seat.unlatched`/`seat.turn`, the `latch` projection folding them into a shared [`LatchState`] and
//! answering `fleet q latch`, the `timer:kernel:sub:latch-idle` subscription opening each ended-turn seat's `relaunch`
//! obligation, and the `relaunch` remedy.
//!
//! The LATCHED verdict is ported in [`crate::precompute::Detector`] (gen3 `Detector.detect` over `effective_env`,
//! `arm_points`, `head_start_cause` and `Outcomes`); this crate stays verdict-free and takes `detect`, `seat_record` and
//! `read_turn` as seams the front supplies (gen3 `mount(kernel, *, detect, seat_record, turn_path, turn, relaunch,
//! page_seat)`), so it has no fleetd-seats dependency and never invents a verdict. The front wires them in
//! `fleetd-front/src/precompute.rs` `latch`. The remedy calls that door with no flags, and only when the seat's live
//! pid is still the obligation's pid and a fresh look at its transcript (`confirm`) says LATCHED too. Exit 0 records the verb's own line. A refusal sends one page, keyed
//! `bones/latch/<obligation id>`, and records "paged" only when that send succeeds.

use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::kernel::{secs, Answer, Breach, Obligation};
use crate::loops::{LatchEntry, LatchPoller, LatchState, RawEvent, SeatRegister, LATCH_ENDED};
use crate::{Bones, Opener};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// The poller's ledger registration (gen3 `kernel.source(LatchRecord("latch", ...))`).
pub const SOURCE_JOB: &str = "timer:kernel:source:latch";
/// The `latch-idle` subscription's registration (gen3 `kernel.subscribe("latch-idle", "latch", due, fire)`).
pub const SUB_JOB: &str = "timer:kernel:sub:latch-idle";
/// The remedy's name (gen3 `kernel.remedy("relaunch", run)`); the ledger row is `timer:kernel:remedy:relaunch`.
pub const REMEDY: &str = "relaunch";

/// `detect()` -> ({seat: pid} LATCHED, Err(why) when the read fails) (gen3 `Detector.detect`). A seam the front wires to
/// [`crate::precompute::Detector::detect_seam`]; this crate stays verdict-free, so the detector is not built here.
pub type Detect = Arc<dyn Fn() -> Result<BTreeMap<String, u32>, String> + Send + Sync>;
/// `seat_record(seat)` -> its register record, `SeatRegister::default()` when it reads none (gen3 `seat_record`).
pub type SeatRecord = Arc<dyn Fn(&str) -> SeatRegister + Send + Sync>;
/// `read_turn(session, now)` -> (state, why), e.g. ("IDLE"/"ERRORED"/"BUSY", why) (gen3 `turn(session, now, record)`).
pub type ReadTurn = Arc<dyn Fn(&str, f64) -> (Option<String>, Option<String>) + Send + Sync>;
/// `confirm(seat, pid)` -> `Ok` when a read of the transcript itself, with nothing held from an earlier one, says this process
/// is LATCHED; `Err(why)` when it does not. Asked once, right before the act ([`crate::precompute::Detector::confirm`]).
pub type Confirm = Arc<dyn Fn(&str, u32) -> Result<(), String> + Send + Sync>;
/// `relaunch(seat)` -> (rc, verb line). The front binds `relaunch_by_kernel(seat, &[])`. rc 0 is the verb's own line.
pub type Relaunch = Arc<dyn Fn(&str) -> (Option<i32>, Option<String>) + Send + Sync>;
/// The limit below the verdict: one relaunch of a seat by this remedy per `again_s`, kept in `file` so a restarted fleetd
/// still knows it. The verdict comes from a detector, and a wrong one convicts the process the relaunch just started: on
/// 12-15 a seat was restarted, read LATCHED again a minute later and had /exit typed into it a second time.
#[derive(Clone)]
pub struct Limit {
    /// {seat: {"at": epoch seconds, "pid": the process that was asked to end}}.
    pub file: PathBuf,
    /// `bones.latch.relaunch_again_s`, read at each ask.
    pub again_s: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// `bones.latch.outcome_window`, read at each ask: 0 turns the detector's outcome check off, so no seat it governs
    /// can read LATCHED and an empty plan is no all-clear.
    pub outcome_window: Arc<dyn Fn() -> f64 + Send + Sync>,
}

/// A record of one short row a seat; one that outgrew this does not read, so it relaunches nothing.
const LIMIT_MAX_BYTES: u64 = 1024 * 1024;

/// What the limit answers when the remedy may not relaunch: [`Limit::take`] acts on it, [`Limit::would`] only says it.
enum Held {
    /// This same process was already asked to end: its relaunch is under way or was refused, and either was said then.
    Asked(String),
    /// A process that came up after the last relaunch reads LATCHED again, or the record cannot say: somebody has to look.
    Look(String),
}

impl Limit {
    /// Why the record does not read, in the words the remedy says it.
    fn unread(&self, why: impl std::fmt::Display) -> Held {
        Held::Look(format!("whether this remedy relaunched it lately is UNKNOWN ({}: {why})", self.file.display()))
    }

    /// The record's rows as read, never written: one that is absent is empty, one that does not parse is UNKNOWN.
    fn read(&self) -> Result<Map<String, Value>, Held> {
        match fleetd_infra::fs::read_no_follow(&self.file, LIMIT_MAX_BYTES, false) {
            Ok((raw, _)) => serde_json::from_slice::<Map<String, Value>>(&raw).map_err(|e| self.unread(e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(self.unread(e)),
        }
    }

    /// The record's verdict for `seat` at `pid`, now: Ok when the remedy may relaunch, Err what it would say instead.
    fn decide(&self, doc: &Map<String, Value>, seat: &str, pid: u32, now: f64) -> Result<(), Held> {
        let Some(last) = doc.get(seat) else { return Ok(()) };
        let at = last.get("at").and_then(Value::as_f64).ok_or_else(|| self.unread(format!("{seat}'s row names no time")))?;
        let was = last.get("pid").and_then(Value::as_u64);
        let again_s = (self.again_s)();
        if now - at >= again_s {
            return Ok(());
        }
        let when = UtcTimestamp::from_unix_parts(at as i64, 0).map(UtcTimestamp::format_utc_seconds).unwrap_or_default();
        if was == Some(u64::from(pid)) {
            return Err(Held::Asked(format!("{seat}'s pid {pid} was already asked to end at {when}; it is not asked twice")));
        }
        Err(Held::Look(format!(
            "this remedy relaunched it at {when}, and one relaunch each bones.latch.relaunch_again_s ({again_s:.0}s) is its limit: either the relaunch did not cure it or the LATCHED read is wrong"
        )))
    }

    /// What the remedy would decide for `seat` at `pid` now, read-only: Ok when it would relaunch, Err why not.
    fn would(&self, seat: &str, pid: u32, now: f64) -> Result<(), Held> {
        self.decide(&self.read()?, seat, pid, now)
    }

    /// Take `seat`'s one relaunch for process `pid`, written down before anything is typed. A record that does not read or
    /// write takes nothing.
    fn take(&self, seat: &str, pid: u32, now: f64) -> Result<(), Held> {
        let mut doc = self.read()?;
        self.decide(&doc, seat, pid, now)?;
        doc.insert(seat.to_owned(), json!({"at": now, "pid": pid}));
        crate::health_passes::atomic_write_json(&self.file, &doc, 0o600).map_err(|e| self.unread(e))
    }
}

/// Send the refusal page. `(body, key) -> Ok(seat the send reached)` or `Err(why nothing was sent)`.
pub type PageSeat = Arc<dyn Fn(&str, &str) -> Result<String, String> + Send + Sync>;

/// The fold the source fills and the projection reads (gen3 `proj.state["seats"]`).
#[derive(Clone)]
struct Core {
    state: Arc<Mutex<LatchState>>,
    detect: Detect,
    seat_record: SeatRecord,
    read_turn: ReadTurn,
}

/// gen3 `LatchRecord("latch", ...)` as a clock body: every run polls the seams, folds what the poller's edges moved into
/// the shared `LatchState` and emits it, and re-arms `every`. The source folds before it emits (conflict.rs's source
/// fills `core.fold` before `ctx.emit_at`), so the fold is whole before `hear` dispatches and the projection and the
/// subscription read a complete state whatever order the clock runs them in; the projection folds the events it hears
/// too (idempotent — `LatchState::apply` is), which keeps an event posted from off the pump (`Bones::post`) in the fold.
struct Source {
    poller: LatchPoller,
    core: Core,
    every: Duration,
}

impl Body for Source {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let (detect, seat_record, read_turn) =
            (Arc::clone(&self.core.detect), Arc::clone(&self.core.seat_record), Arc::clone(&self.core.read_turn));
        let polled = self.poller.poll(now, move || detect(), move |seat| seat_record(seat), move |session, at| read_turn(session, at));
        let why = self.poller.why.take();
        {
            let mut state = hold(&self.core.state);
            for e in &polled {
                state.apply(&bus_event(e, now));
            }
        }
        let moved = !polled.is_empty();
        for e in polled {
            ctx.emit_at(&e.etype, &e.key, e.data, instant(e.at));
        }
        ctx.wake_in(self.every);
        match why {
            Some(why) => Outcome::Failed(format!("latch: {why}")),
            None if !moved => Outcome::Unchanged,
            None => Outcome::Changed,
        }
    }
}

/// A polled raw event as the fold's own event (gen3 `apply(ev)` reads `etype`/`at`/`data`; the seq is the bus's, the
/// source is this job's, and neither is read by `LatchState::apply`).
fn bus_event(e: &RawEvent, at: f64) -> crate::loops::BusEvent {
    crate::loops::BusEvent {
        seq: 0,
        etype: e.etype.clone(),
        at,
        key: e.key.clone(),
        data: e.data.clone(),
        source: SOURCE_JOB.to_string(),
    }
}

/// The `latch` projection (gen3 `kernel.project("latch", ...)`): folds `seat.latched`/`seat.unlatched`/`seat.turn` into
/// the shared `LatchState` and answers `fleet q latch` from it. Its reads are the seat events, never a poll; `--would`
/// adds the remedy's own two reads (the live register pid and the one-relaunch limit) without acting on them.
struct Projection {
    state: Arc<Mutex<LatchState>>,
    live_record: SeatRecord,
    limit: Limit,
}

impl Body for Projection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let mut changed = false;
        let mut state = hold(&self.state);
        for e in ctx.events() {
            if !e.etype.starts_with("seat.") {
                continue;
            }
            let ev = crate::loops::BusEvent {
                seq: e.seq,
                etype: e.etype.clone(),
                at: secs(e.at),
                key: e.key.clone(),
                data: e.data.clone(),
                source: e.source.clone(),
            };
            state.apply(&ev);
            changed = true;
        }
        if changed {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        if args.iter().any(|a| a == "--would") {
            return Some(self.would(secs(SystemTime::now())));
        }
        Some(hold(&self.state).query())
    }
}

impl Projection {
    /// `fleet q latch --would`: per LATCHED seat, the remedy's would-be decision and why, from the reads it makes before
    /// an act (the fold's turn, the live register pid and the one-relaunch limit). Read-only: nothing is taken, typed,
    /// started or written down. The fresh look at the transcript it asks last is not run here (it keeps its own read
    /// cursor), so a WOULD is the decision up to that look.
    fn would(&self, now: f64) -> Vec<String> {
        let seats: Vec<(String, LatchEntry)> = hold(&self.state).seats.iter().map(|(s, e)| (s.clone(), e.clone())).collect();
        // bones.latch.outcome_window 0 turns the detector's outcome check off: nothing can read LATCHED, so an empty
        // list is the check being off, never an all-clear.
        let window = (self.limit.outcome_window)();
        let off = window <= 0.0;
        let mut out = vec![if off {
            format!("latch would: the detector is off (bones.latch.outcome_window is {window:.0}): no seat reads LATCHED, so this plan is no all-clear")
        } else {
            format!("latch would: {} seat(s) LATCHED; it acts only on an ended turn, after one fresh look at the transcript (not run by this read)", seats.len())
        }];
        for (seat, entry) in &seats {
            out.push(self.would_seat(seat, entry, now));
        }
        if seats.is_empty() && !off {
            out.push("  no seat is LATCHED: the latch would do nothing".into());
        }
        out.push("  seats not listed are not LATCHED: the latch does nothing to them".into());
        out
    }

    /// One seat's line: the same order the remedy decides in (`mount`'s `relaunch` arm), each stop naming its reason.
    fn would_seat(&self, seat: &str, entry: &LatchEntry, now: f64) -> String {
        let pid = entry.pid;
        let Some(turn) = entry.turn.as_ref() else {
            return format!("  {seat}  pid {pid} - waits: its turn is not read yet");
        };
        let state = turn.state.as_deref().unwrap_or("UNKNOWN");
        if !LATCH_ENDED.contains(&state) {
            let why = turn.why.as_deref().filter(|w| !w.is_empty()).map(|w| format!(" ({w})")).unwrap_or_default();
            return format!("  {seat}  pid {pid} - waits: turn {state} has not ended{why}");
        }
        if turn.live_pid != Some(pid) {
            return match turn.live_pid {
                Some(live) => format!("  {seat}  pid {pid} - waits: the ended turn was read at pid {live}, not the latched pid"),
                None => format!("  {seat}  pid {pid} - waits: the ended turn names no live pid"),
            };
        }
        match (self.live_record)(seat).session_pid {
            Some(live) if live == pid => {}
            Some(live) => return format!("  {seat}  pid {pid} - would do nothing: it left LATCHED (it runs as pid {live})"),
            None => {
                return format!(
                    "  {seat}  pid {pid} - would wait: its register names no live pid, so whether pid {pid} still runs is UNKNOWN; it is looked at again"
                )
            }
        }
        match self.limit.would(seat, pid, now) {
            Ok(()) => format!(
                "  {seat}  pid {pid} - WOULD relaunch `fleet seat relaunch {seat}` at its ended turn; a refused relaunch pages the lead"
            ),
            Err(Held::Asked(why)) => format!("  {seat}  pid {pid} - would do nothing: {why}"),
            Err(Held::Look(why)) => format!("  {seat}  pid {pid} - would NOT relaunch; it would page instead: {why}"),
        }
    }
}

/// The `latch-idle` subscription (gen3 `kernel.subscribe("latch-idle", "latch", due, fire)`): each run re-derives the
/// seats at an ended turn and opens each one's `relaunch` obligation (the kernel dedupes by id, as gen3's obligate does).
struct Sub {
    state: Arc<Mutex<LatchState>>,
    opener: Opener,
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let ready = hold(&self.state).ready();
        let mut failed = Vec::new();
        for item in &ready {
            let (seat, pid) = match item.rsplit_once('@') {
                Some((s, p)) => (s.to_string(), p.to_string()),
                None => {
                    failed.push(format!("ready key {item} names no seat@pid"));
                    continue;
                }
            };
            let oid = format!("relaunch/{seat}@{pid}");
            let (sseat, spid) = (seat.clone(), pid.clone());
            let held = Arc::clone(&self.state);
            // gen3 `gone`, as the discharge: the duty ends when this seat is no longer LATCHED at this pid.
            let discharge: crate::kernel::Discharge = Box::new(move |_| {
                let st = hold(&held);
                Ok(match st.seats.get(&sseat) {
                    Some(h) if h.pid.to_string() == spid => None,
                    _ => Some(format!("{sseat} left LATCHED (pid {spid}) before its relaunch")),
                })
            });
            let ob = Obligation {
                id: oid,
                owner: seat.clone(),
                deadline: ctx.now,
                remedy: REMEDY.into(),
                args: json!({"seat": seat, "pid": pid}),
                why: format!("{seat} is LATCHED and its turn has ended IDLE"),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Event("seat.latched".into()), Input::Event("seat.unlatched".into())],
                discharge,
            };
            if let Err(e) = self.opener.obligate(ob) {
                failed.push(format!("{seat}@{pid}: {e}"));
            }
        }
        if !failed.is_empty() {
            return Outcome::Failed(failed.join("; "));
        }
        Outcome::Unchanged
    }
}

/// Mount the trio plus the projection on `bones` (gen3 `latch.py mount`): the `latch` source, the `latch` projection,
/// the `latch-idle` subscription and the `relaunch` remedy. `detect`, `seat_record` and `read_turn` are the seams the
/// front supplies — the verdict is [`crate::precompute::Detector`]'s, this crate stays verdict-free. `confirm` is the
/// verdict's fresh look, asked before anything is written down or typed. `relaunch` is the door, `limit` how often one seat may be sent through it, and `page` sends a refusal. The remedy is not idempotent.
#[allow(clippy::too_many_arguments)]
pub fn mount(
    bones: &Bones,
    every: Duration,
    detect: Detect,
    seat_record: SeatRecord,
    read_turn: ReadTurn,
    confirm: Confirm,
    relaunch: Relaunch,
    limit: Limit,
    page: PageSeat,
) -> Result<(), String> {
    let state = Arc::new(Mutex::new(LatchState::default()));
    let live_record = Arc::clone(&seat_record);
    // The projection's own copy, before the remedy closure takes the limit.
    let plan_limit = limit.clone();
    // One breach, one call. A live pid that is no longer the obligation's pid does not call. Exit 0 is the verb line.
    bones.remedy(REMEDY, false, Box::new(move |b: &Breach| {
        let Some(seat) = b.args.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Answer::Done("REFUSED: the obligation names no seat".to_owned());
        };
        let Some(pid) = b.args.get("pid").and_then(Value::as_str).and_then(|s| s.parse::<u32>().ok()) else {
            return Answer::Done(format!("REFUSED: {seat}'s obligation names no pid"));
        };
        // A register that names no pid (it did not read, or the seat is between processes) says nothing about this one: look
        // again at the next poll, where a seat that did leave LATCHED ends the duty by its discharge. Recorded as done, it
        // would never be tried again.
        match live_record(seat).session_pid {
            Some(live) if live == pid => {}
            Some(live) => return Answer::Done(format!("{seat} left LATCHED (pid {pid}) before its relaunch: it runs as pid {live}")),
            None => return Answer::Retry { why: format!("{seat}'s register names no live pid, so whether pid {pid} still runs is UNKNOWN"), after: every },
        }
        // The poll's verdict rests on what it held; this one on the transcript. Where they disagree nothing happens, the
        // ledger's row says so, and the next poll, which holds nothing of it any more, ends the duty.
        if let Err(why) = confirm(seat, pid) {
            return Answer::Retry { why: format!("the poll read {seat} LATCHED (pid {pid}) and a fresh look at its transcript does not: {why}. Nothing was typed and nothing was restarted"), after: every };
        }
        let tell = |body: &str| match page(body, &format!("bones/latch/{}", b.id)) {
            Ok(to) => format!("paged @{to}"),
            Err(why) => format!("page NOT delivered ({why})"),
        };
        match limit.take(seat, pid, secs(SystemTime::now())) {
            Ok(()) => {}
            Err(Held::Asked(why)) => return Answer::Done(why),
            Err(Held::Look(why)) => {
                let sent = tell(&format!("[ACT] {seat} reads LATCHED (pid {pid}), but {why}. Nothing was typed and nothing was restarted. Look at `fleet q latch` and `fleet precompute status`."));
                return Answer::Done(format!("REFUSED: {why}; {sent}. Nothing was restarted."));
            }
        }
        match relaunch(seat) {
            (Some(0), said) => Answer::Done(said.unwrap_or_default()),
            (rc, said) => {
                let said = said.unwrap_or_default();
                let exit = rc.map_or("none".to_string(), |n| n.to_string());
                let sent = tell(&format!(
                    "[ACT] {seat} is LATCHED (pid {pid}) and `fleet seat relaunch {seat}` at its ended turn refused (exit {exit}): {said}. Nothing was restarted."
                ));
                Answer::Done(format!(
                    "REFUSED (exit {exit}): `fleet seat relaunch {seat}` refused: {said}; {sent}. Nothing was restarted."
                ))
            }
        }
    }))?;
    let plan_record = Arc::clone(&seat_record);
    let core = Core {
        state: Arc::clone(&state),
        detect,
        seat_record,
        read_turn,
    };
    bones.project(
        "latch",
        5,
        Mount {
            inputs: vec![Input::Event("seat.latched".into()), Input::Event("seat.unlatched".into()), Input::Event("seat.turn".into())],
            due_in: None,
            at_start: true,
            doc: "seats read LATCHED, and whether each has ended its turn (--would: what the relaunch remedy would do)".into(),
            body: Box::new(Projection { state: Arc::clone(&state), live_record: plan_record, limit: plan_limit }),
        },
    )?;
    let sub = Sub { state: Arc::clone(&state), opener: bones.opener() };
    bones.mount(
        SUB_JOB,
        Mount {
            inputs: vec![Input::Event("seat.turn".into())],
            due_in: None,
            at_start: true,
            doc: "each seat at an ended turn opens its relaunch obligation".into(),
            body: Box::new(sub),
        },
    )?;
    let source = Source {
        poller: LatchPoller::new(every.as_secs_f64()),
        core,
        every,
    };
    bones.mount(
        SOURCE_JOB,
        Mount {
            inputs: Vec::new(),
            due_in: Some(every),
            at_start: false,
            doc: "the LATCHED read: which seats a poller holds, and each one's turn".into(),
            body: Box::new(source),
        },
    )
}

/// gen3's f64 epoch seconds as a `SystemTime` (`Kernel.emit(at=)`).
fn instant(at: f64) -> SystemTime {
    crate::clock::safe_system_time(at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::LatchTurn;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("g5latch-plan-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn turn(state: &str, live: Option<u32>) -> LatchTurn {
        LatchTurn { seat: "seat-a".into(), pid: 4242, session: Some("s1".into()), live_pid: live, state: Some(state.into()), why: Some("its turn ended".into()), at: 0.0 }
    }

    fn latched(turn: Option<LatchTurn>) -> LatchState {
        let mut st = LatchState::default();
        st.seats.insert("seat-a".into(), LatchEntry { pid: 4242, since: 0.0, turn });
        st
    }

    /// The projection read at now=1000 over `window` (`bones.latch.outcome_window`) and a day's relaunch limit. Returns the
    /// plan lines and the limit record's path, so a test can prove the read wrote nothing.
    fn plan_with(root: &std::path::Path, state: LatchState, live: Option<u32>, window: f64) -> (Vec<String>, PathBuf) {
        let file = root.join("latch-relaunch.json");
        let p = Projection {
            state: Arc::new(Mutex::new(state)),
            live_record: Arc::new(move |_seat| SeatRegister { session: Some("s1".into()), session_pid: live, turn_stamp: None }),
            limit: Limit { file: file.clone(), again_s: Arc::new(|| 86_400.0), outcome_window: Arc::new(move || window) },
        };
        (p.would(1_000.0), file)
    }

    fn plan(root: &std::path::Path, state: LatchState, live: Option<u32>) -> (Vec<String>, PathBuf) {
        plan_with(root, state, live, 6.0)
    }

    /// A window of 0 turns the detector off: the first line says so, and an empty list is not read as all well.
    #[test]
    fn a_zero_outcome_window_says_the_detector_is_off() {
        let root = scratch("off");
        let (lines, _file) = plan_with(&root, LatchState::default(), Some(4242), 0.0);
        assert!(lines[0].contains("the detector is off"), "{lines:?}");
        assert!(lines[0].contains("bones.latch.outcome_window"), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("the latch would do nothing")), "{lines:?}");
    }

    /// Where the latch would act: an unspent limit, the same live pid and an ended turn say so, and nothing is taken.
    #[test]
    fn a_would_plan_says_relaunch_and_takes_nothing() {
        let root = scratch("act");
        let (lines, file) = plan(&root, latched(Some(turn("IDLE", Some(4242)))), Some(4242));
        assert!(lines.iter().any(|l| l.contains("WOULD relaunch")), "{lines:?}");
        assert!(!file.exists(), "the plan writes no record: {lines:?}");
    }

    /// Where it would not: the same pid was already asked to end, so it is not asked twice and no page follows.
    #[test]
    fn a_limit_spent_on_this_pid_is_said_not_taken_again() {
        let root = scratch("asked");
        let held = json!({"seat-a": {"at": 990.0, "pid": 4242}}).to_string();
        std::fs::write(root.join("latch-relaunch.json"), &held).unwrap();
        let (lines, file) = plan(&root, latched(Some(turn("IDLE", Some(4242)))), Some(4242));
        assert!(lines.iter().any(|l| l.contains("not asked twice")), "{lines:?}");
        assert_eq!(std::fs::read_to_string(file).unwrap(), held, "the plan never rewrites the record");
    }

    /// A limit spent on another process holds the next relaunch and pages instead: the plan says both.
    #[test]
    fn a_limit_spent_on_another_pid_would_page() {
        let root = scratch("page");
        std::fs::write(root.join("latch-relaunch.json"), json!({"seat-a": {"at": 990.0, "pid": 77}}).to_string()).unwrap();
        let (lines, _file) = plan(&root, latched(Some(turn("IDLE", Some(4242)))), Some(4242));
        assert!(lines.iter().any(|l| l.contains("would NOT relaunch") && l.contains("would page")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("bones.latch.relaunch_again_s")), "{lines:?}");
    }

    /// A record that does not read would relaunch nothing: UNKNOWN is not a clean slate.
    #[test]
    fn an_unreadable_record_would_relaunch_nothing() {
        let root = scratch("unread");
        std::fs::write(root.join("latch-relaunch.json"), "{not json").unwrap();
        let (lines, _file) = plan(&root, latched(Some(turn("IDLE", Some(4242)))), Some(4242));
        assert!(lines.iter().any(|l| l.contains("would NOT relaunch") && l.contains("UNKNOWN")), "{lines:?}");
    }

    /// The register, read again: a seat that runs as another pid left LATCHED, and one it cannot name is looked at again.
    #[test]
    fn a_moved_or_unreadable_process_is_not_relaunched() {
        let root = scratch("moved");
        let (moved, _) = plan(&root, latched(Some(turn("IDLE", Some(4242)))), Some(100));
        assert!(moved.iter().any(|l| l.contains("left LATCHED") && l.contains("pid 100")), "{moved:?}");
        let (unknown, _) = plan(&root, latched(Some(turn("IDLE", Some(4242)))), None);
        assert!(unknown.iter().any(|l| l.contains("whether pid 4242 still runs is UNKNOWN")), "{unknown:?}");
    }

    /// A turn that has not ended opens no obligation, so the plan says it waits instead of naming a relaunch.
    #[test]
    fn a_busy_turn_waits() {
        let root = scratch("busy");
        let (lines, file) = plan(&root, latched(Some(turn("BUSY", Some(4242)))), Some(4242));
        assert!(lines.iter().any(|l| l.contains("waits: turn BUSY")), "{lines:?}");
        assert!(!file.exists(), "{lines:?}");
    }
}