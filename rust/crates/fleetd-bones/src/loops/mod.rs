//! Bones loops, pulse, latch, events and live wiring (Gen3 `fleetd/bones/{loops,pulse,latch,events,live}.py`).
//!
//! - `events`: typed live event bus (`EventBus`), cadence ticks (`CadenceTick`), edge debounce (`EdgeLatch`),
//!   and stat-keyed `FileTail` with rotation/truncation `source.gap`, `SkipLine` accounting, and fault retry.
//! - `ratings`: self-healing loop outcome decoders, deduplication, horizon pruning, hand-remedy ownership join,
//!   rating counts, `fleet heal judge`, and `fleet q loops`.
//! - `latch`: LATCHED seat turn tracking (`LatchPoller`, `LatchState`, `ready`, `query`).
//! - `pulse`: single-line state synthesis (`pulse_line`, `pulse_age`) and its projection `fleet q pulse` (`mount_pulse`).
//! - `live`: release artifact commit helper (`release_commit`).

pub mod ratings;
pub use ratings::*;

use crate::clock::{hold, now_system_time, Body, Ctx, Mount, Outcome};
use crate::kernel::{clock_hm, secs, Kernel, State};
use crate::Bones;
use fleetd_infra::tail::{stat_key, StatKey};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

// -- Event types & live bus (fleetd/bones/events.py) ----------------------------------------------------------------

/// Every event type admitted by the bones event bus (Gen3 `events.py` `TYPES`).
pub const KNOWN_EVENT_TYPES: &[&str] = &[
    "actuator.acted", "actuator.overridden", "actuator.demoted", "actuator.anomaly", "override.forced", "actuator.sensor_health",
    "actuator.gate_reopened", "hook.tail", "land.pushed", "land.called", "keeper.record", "keeper.episode", "keeper.judged",
    "follow.record", "place.outcome", "capacity.generation", "pool.ready", "pool.result", "pool.said", "seat.latched",
    "seat.unlatched", "seat.turn", "seat.wall_park", "seat.wall_effect", "owner.push", "owner.card", "settings.duty",
    "seat.model", "seat.lsp_cap", "seat.woken", "seat.width", "seat.affected", "seat.memory", "seat.reserve_parked",
    "seat.family_rested", "seat.folded", "seat.session", "seat.idle", "seat.lanefill", "seat.laneslot", "seat.health",
    "lane.ended", "release.flipped", "source.gap", "goal.read", "session.seen", "check.outcome", "check.fixed",
    "rule.label", "rule.pinned", "land.cost", "seat.value_attribution", "seat.value_prices", "seat.value_mood",
    "review.findings", "routes.counted", "inbox.row", "ask.posted", "ask.reply", "ask.rerouted", "ask.committed",
    "ask.landed", "ask.unseen", "ask.readable", "act.posted", "outbound.asked", "outbound.answered", "act.closed",
    "conflict.delivered", "conflict.closed", "conflict.on_main", "conflict.on_main_withdrawn", "conflict.on_main_rejected",
    "bnw.row", "feedback.pain", "feedback.kudos", "loop.outcome", "loop.judged", "loop.hand", "promise.said",
    "promise.started", "promise.due", "retro_complete.opened", "retro_complete.closed", "rule.fired",
    "obligation.opened", "obligation.discharged", "obligation.breached", "obligation.retried", "obligation.reopened",
];

pub fn is_known_event_type(etype: &str) -> bool {
    KNOWN_EVENT_TYPES.contains(&etype)
}

/// One raw event produced by a source before the bus numbers it.
#[derive(Clone, Debug, PartialEq)]
pub struct RawEvent {
    pub etype: String,
    pub at: f64,
    pub key: String,
    pub data: Value,
}

/// One numbered event in the live event bus (Gen3 `events.Event`).
#[derive(Clone, Debug, PartialEq)]
pub struct BusEvent {
    pub seq: u64,
    pub etype: String,
    pub at: f64,
    pub key: String,
    pub data: Value,
    pub source: String,
}

/// Read state of a `FileTail` source (Gen3 `events.FileTail.read_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadState {
    Never,
    Read,
    Absent,
    Unreadable,
}

impl ReadState {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadState::Never => "never",
            ReadState::Read => "read",
            ReadState::Absent => "absent",
            ReadState::Unreadable => "unreadable",
        }
    }
}

/// Result of decoding one line in `FileTail`.
#[derive(Clone, Debug)]
pub enum DecodeAction {
    Events(Vec<RawEvent>),
    Skip(String),
    Fault(String),
}

/// Result of one bounded `FileTail` read slice.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PollSlice {
    pub events: Vec<RawEvent>,
    pub bytes_read: u64,
    pub remaining_bytes: u64,
}

impl PollSlice {
    pub fn has_more(&self) -> bool { self.remaining_bytes > 0 }
}

/// Optional cold-start seeker: given an open regular file, its byte size, and `now` (unix seconds),
/// returns a line-boundary byte offset to start reading from on a cold start or reset (clamped to `size`).
pub type ColdSeeker = Box<dyn Fn(&mut std::fs::File, u64, f64) -> std::io::Result<u64> + Send>;

/// Append-only text ledger reader past a byte offset with rotation/truncation gap detection, `SkipLine`
/// accounting, and unconsumed-row fault retry (Gen3 `events.FileTail`).
pub struct FileTail {
    pub name: String,
    pub path: PathBuf,
    pub offset: u64,
    pub identity: Option<(u64, u64)>,
    pub bytes_read: u64,
    pub read_state: ReadState,
    pub why: Option<String>,
    pub line: u64,
    pub skipped: u64,
    pub skip_why: Option<String>,
    decode_gap: Option<((u64, u64), u64)>,
    cold_seek: Option<ColdSeeker>,
}

impl FileTail {
    pub fn new(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            path: path.into(),
            offset: 0,
            identity: None,
            bytes_read: 0,
            read_state: ReadState::Never,
            why: None,
            line: 0,
            skipped: 0,
            skip_why: None,
            decode_gap: None,
            cold_seek: None,
        }
    }

    /// Attach a cold-start seeker used on first read or rotation/truncation reset to skip stale history.
    pub fn with_cold_seek(mut self, seek: ColdSeeker) -> Self {
        self.cold_seek = Some(seek);
        self
    }

    /// Unread bytes currently on disk past this tail's cursor (`0` if absent, unreadable, or at EOF).
    pub fn unread_bytes(&self) -> u64 {
        let Ok(Some(st)) = stat_key(&self.path) else { return 0 };
        if self.identity != Some((st.dev, st.ino)) || st.size < self.offset { st.size } else { st.size - self.offset }
    }

    /// Adopt another tail's cursor after its file rotated into this tail's path (same dev+ino).
    pub fn adopt_cursor_from(&mut self, prior: &FileTail) {
        (self.identity, self.offset, self.line, self.decode_gap, self.why) =
            (prior.identity, prior.offset, prior.line, prior.decode_gap, None);
    }

    pub fn poll<F: FnMut(&str, f64) -> DecodeAction>(&mut self, now: f64, decode_line: F) -> Vec<RawEvent> {
        self.poll_bounded(now, u64::MAX, decode_line).events
    }

    /// Poll at most `max_bytes` of complete lines past `self.offset`, always making forward progress of at least
    /// one complete line if a single line exceeds `max_bytes`. Stops cleanly on incomplete trailing lines and
    /// decode faults; sets `remaining_bytes > 0` only when stopped by `max_bytes` with more bytes on disk.
    pub fn poll_bounded<F>(&mut self, now: f64, max_bytes: u64, mut decode_line: F) -> PollSlice
    where
        F: FnMut(&str, f64) -> DecodeAction,
    {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink()) {
            self.read_state = ReadState::Unreadable;
            self.why = Some(format!("refusing symlink {}", self.path.display()));
            return PollSlice::default();
        }
        let st: StatKey = match stat_key(&self.path) {
            Ok(Some(k)) => k,
            Ok(None) => {
                self.read_state = ReadState::Absent;
                self.why = None;
                return PollSlice::default();
            }
            Err(e) => {
                self.read_state = ReadState::Unreadable;
                self.why = Some(format!("cannot stat {}: {e}", self.path.display()));
                return PollSlice::default();
            }
        };
        let ident = (st.dev, st.ino);
        let mut out = Vec::new();
        let mut need_cold_seek = false;
        if self.identity != Some(ident) || st.size < self.offset {
            if self.identity.is_some() {
                let why = if self.identity != Some(ident) {
                    "rotated".to_string()
                } else {
                    format!("truncated below offset {}", self.offset)
                };
                out.push(RawEvent {
                    etype: "source.gap".into(),
                    at: now,
                    key: format!("{}@{}", self.name, now as i64),
                    data: json!({"source": self.name, "why": why}),
                });
            }
            self.identity = Some(ident);
            self.offset = 0;
            self.line = 0;
            self.decode_gap = None;
            need_cold_seek = self.cold_seek.is_some();
        }
        if st.size == self.offset {
            self.read_state = ReadState::Read;
            self.why = None;
            return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
        }
        let mut file = match fleetd_infra::fs::open_no_follow(
            &self.path,
            std::fs::OpenOptions::new().read(true),
            true,
        ) {
            Ok(f) => f,
            Err(e) => {
                self.read_state = ReadState::Unreadable;
                self.why = Some(format!("cannot read {}: {e}", self.path.display()));
                return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
            }
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            self.read_state = ReadState::Unreadable;
            self.why = Some(format!("cannot read {}: not a regular file", self.path.display()));
            return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
        }
        if need_cold_seek {
            if let Some(seeker) = self.cold_seek.as_ref() {
                if let Ok(pos) = seeker(&mut file, st.size, now) {
                    self.offset = pos.min(st.size);
                }
            }
            if self.offset >= st.size {
                self.read_state = ReadState::Read;
                self.why = None;
                return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
            }
        }
        let start_offset = self.offset;
        let buf_cap = (max_bytes as usize).clamp(8 * 1024, 64 * 1024);
        let mut reader = BufReader::with_capacity(buf_cap, file);
        if let Err(e) = reader.seek(SeekFrom::Start(self.offset)) {
            self.read_state = ReadState::Unreadable;
            self.why = Some(format!("cannot read {}: {e}", self.path.display()));
            return PollSlice { events: out, bytes_read: 0, remaining_bytes: 0 };
        }
        let mut raw = Vec::new();
        let mut slice_bytes: u64 = 0;
        let mut hit_cap = false;
        loop {
            if slice_bytes > 0 && slice_bytes >= max_bytes {
                hit_cap = true;
                break;
            }
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) => break,
                Ok(n) => {
                    if !raw.ends_with(b"\n") {
                        break;
                    }
                    let n_u64 = n as u64;
                    self.bytes_read += n_u64;
                    slice_bytes += n_u64;
                    let text = String::from_utf8_lossy(&raw);
                    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
                    match decode_line(trimmed, now) {
                        DecodeAction::Events(evs) => {
                            self.line += 1;
                            self.offset += n_u64;
                            self.decode_gap = None;
                            out.extend(evs);
                        }
                        DecodeAction::Skip(reason) => {
                            self.skipped += 1;
                            self.skip_why = Some(format!("line {}: {reason}", self.line + 1));
                            self.line += 1;
                            self.offset += n_u64;
                            self.decode_gap = None;
                        }
                        DecodeAction::Fault(err) => {
                            self.read_state = ReadState::Unreadable;
                            let why = format!(
                                "cannot decode {} at line {} (byte {}): {err}",
                                self.path.display(),
                                self.line + 1,
                                self.offset
                            );
                            self.why = Some(why.clone());
                            if self.decode_gap != Some((ident, self.offset)) {
                                out.push(RawEvent {
                                    etype: "source.gap".into(),
                                    at: now,
                                    key: format!("{}@{}", self.name, self.offset),
                                    data: json!({"source": self.name, "why": why}),
                                });
                                self.decode_gap = Some((ident, self.offset));
                            }
                            if st.size >= fleetd_infra::fs::COLD_FADVISE_BYTES && slice_bytes > 0 {
                                fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), start_offset, slice_bytes);
                            }
                            return PollSlice { events: out, bytes_read: slice_bytes, remaining_bytes: 0 };
                        }
                    }
                }
                Err(e) => {
                    self.read_state = ReadState::Unreadable;
                    self.why = Some(format!("cannot read {}: {e}", self.path.display()));
                    return PollSlice { events: out, bytes_read: slice_bytes, remaining_bytes: 0 };
                }
            }
        }
        if st.size >= fleetd_infra::fs::COLD_FADVISE_BYTES && slice_bytes > 0 {
            fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), start_offset, slice_bytes);
        }
        self.read_state = ReadState::Read;
        self.why = None;
        let remaining_bytes = if hit_cap {
            let len = reader.get_ref().metadata().map_or(st.size, |m| m.len());
            len.saturating_sub(self.offset)
        } else {
            0
        };
        PollSlice { events: out, bytes_read: slice_bytes, remaining_bytes }
    }
}

/// Configurable cadence timer source (Gen3 `events.Tick`).
#[derive(Clone, Debug)]
pub struct CadenceTick {
    pub name: String,
    pub every_s: f64,
    pub next_at: Option<f64>,
    pub own_clock: bool,
    pub why: Option<String>,
}

impl CadenceTick {
    pub fn new(name: impl Into<String>, every_s: f64, own_clock: bool) -> Self {
        Self {
            name: name.into(),
            every_s: every_s.max(0.0),
            next_at: None,
            own_clock,
            why: None,
        }
    }

    pub fn due(&self, now: f64) -> bool {
        self.next_at.is_none_or(|nxt| now >= nxt)
    }

    pub fn poll<F>(&mut self, now: f64, f: F) -> Vec<RawEvent>
    where
        F: FnOnce(f64) -> Result<Vec<RawEvent>, String>,
    {
        if !self.due(now) {
            return Vec::new();
        }
        self.next_at = Some(now + self.every_s);
        match f(now) {
            Ok(evs) => {
                self.why = None;
                evs
            }
            Err(e) => {
                self.why = Some(e);
                Vec::new()
            }
        }
    }

    pub fn last_poll_at(&self) -> Option<f64> {
        self.next_at.map(|nxt| nxt - self.every_s)
    }
}

/// Edge-triggered key-change subscription with debounce (fires only when `key` changes to a new `Some`).
#[derive(Clone, Debug, Default)]
pub struct EdgeLatch {
    last_key: Option<String>,
    pub fires: u64,
}

impl EdgeLatch {
    pub fn evaluate(&mut self, key: Option<String>) -> Option<String> {
        if key == self.last_key {
            return None;
        }
        self.last_key = key.clone();
        if key.is_some() {
            self.fires += 1;
        }
        key
    }

    pub fn current(&self) -> Option<&str> {
        self.last_key.as_deref()
    }
}

/// Bounded in-memory event bus validating `KNOWN_EVENT_TYPES` and assigning monotonic sequence numbers.
#[derive(Clone, Debug)]
pub struct EventBus {
    cap: usize,
    seq: u64,
    ring: VecDeque<BusEvent>,
}

impl EventBus {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            seq: 0,
            ring: VecDeque::new(),
        }
    }

    pub fn emit(&mut self, source: &str, raw: RawEvent) -> Result<BusEvent, String> {
        if !is_known_event_type(&raw.etype) {
            return Err(format!("unknown event type: {}", raw.etype));
        }
        self.seq += 1;
        let ev = BusEvent {
            seq: self.seq,
            etype: raw.etype,
            at: raw.at,
            key: raw.key,
            data: raw.data,
            source: source.to_string(),
        };
        self.ring.push_back(ev.clone());
        while self.ring.len() > self.cap {
            self.ring.pop_front();
        }
        Ok(ev)
    }

    pub fn since(&self, seq: u64, prefix: Option<&str>) -> Vec<&BusEvent> {
        self.ring
            .iter()
            .filter(|e| e.seq > seq && prefix.is_none_or(|p| e.etype.starts_with(p)))
            .collect()
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }
}

// -- Latch (fleetd/bones/latch.py) ----------------------------------------------------------------------------------

pub const LATCH_ENDED: &[&str] = &["IDLE", "ERRORED"];

#[derive(Clone, Debug, PartialEq)]
pub struct LatchTurn {
    pub seat: String,
    pub pid: u32,
    pub session: Option<String>,
    pub live_pid: Option<u32>,
    pub state: Option<String>,
    pub why: Option<String>,
    pub at: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LatchEntry {
    pub pid: u32,
    pub since: f64,
    pub turn: Option<LatchTurn>,
}

/// Projection `latch`: latched seats and their turn (Gen3 `latch.init`/`apply`/`ready`/`query`).
#[derive(Clone, Debug, Default)]
pub struct LatchState {
    pub seats: BTreeMap<String, LatchEntry>,
}

impl LatchState {
    pub fn apply(&mut self, ev: &BusEvent) {
        let Some(d) = ev.data.as_object() else {
            return;
        };
        let Some(seat) = d.get("seat").and_then(Value::as_str) else {
            return;
        };
        let Some(pid) = d
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
        else {
            return;
        };
        match ev.etype.as_str() {
            "seat.latched" => {
                if self.seats.get(seat).is_none_or(|h| h.pid != pid) {
                    self.seats.insert(
                        seat.to_string(),
                        LatchEntry {
                            pid,
                            since: ev.at,
                            turn: None,
                        },
                    );
                }
            }
            "seat.unlatched" => {
                if self.seats.get(seat).is_some_and(|h| h.pid == pid) {
                    self.seats.remove(seat);
                }
            }
            "seat.turn" => {
                if let Some(held) = self.seats.get_mut(seat) {
                    if held.pid == pid {
                        held.turn = Some(LatchTurn {
                            seat: seat.to_string(),
                            pid,
                            session: d.get("session").and_then(Value::as_str).map(str::to_owned),
                            live_pid: d
                                .get("live_pid")
                                .and_then(Value::as_u64)
                                .and_then(|p| u32::try_from(p).ok()),
                            state: d.get("state").and_then(Value::as_str).map(str::to_owned),
                            why: d.get("why").and_then(Value::as_str).map(str::to_owned),
                            at: ev.at,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    pub fn ready(&self) -> Vec<String> {
        self.seats
            .iter()
            .filter_map(|(seat, r)| {
                let t = r.turn.as_ref()?;
                let ended = t.state.as_deref().is_some_and(|s| LATCH_ENDED.contains(&s));
                (ended && t.live_pid == Some(r.pid)).then(|| format!("{seat}@{}", r.pid))
            })
            .collect()
    }

    pub fn query(&self) -> Vec<String> {
        let ready_count = self.ready().len();
        let mut out = vec![format!(
            "latch: {} seat(s) LATCHED, {} at an ended turn",
            self.seats.len(),
            ready_count
        )];
        for (seat, r) in &self.seats {
            let state = r
                .turn
                .as_ref()
                .and_then(|t| t.state.as_deref())
                .unwrap_or("UNKNOWN");
            let why = r
                .turn
                .as_ref()
                .and_then(|t| t.why.as_deref())
                .filter(|w| !w.is_empty())
                .map(|w| format!(" ({w})"))
                .unwrap_or_default();
            out.push(format!(
                "  {:<20} pid {:<8} since {}  turn {}{}",
                seat,
                r.pid,
                clock_hm(Some(r.since)),
                state,
                why
            ));
        }
        out
    }
}

#[derive(Clone, Debug, Default)]
pub struct SeatRegister {
    pub session: Option<String>,
    pub session_pid: Option<u32>,
    pub turn_stamp: Option<String>,
}

type LatchMark = (Option<String>, Option<u32>, Option<String>);
type LatchSeen = (LatchMark, Option<String>);

/// Poller for `seat.latched`, `seat.unlatched`, and `seat.turn` events (Gen3 `latch.LatchRecord`).
#[derive(Clone, Debug)]
pub struct LatchPoller {
    pub every_s: f64,
    next_at: f64,
    latched: BTreeMap<String, u32>,
    seen: BTreeMap<String, LatchSeen>,
    pub why: Option<String>,
}

impl LatchPoller {
    pub fn new(every_s: f64) -> Self {
        Self {
            every_s: every_s.max(1.0),
            next_at: 0.0,
            latched: BTreeMap::new(),
            seen: BTreeMap::new(),
            why: None,
        }
    }

    pub fn poll<D, R, T>(
        &mut self,
        now: f64,
        mut detect: D,
        mut seat_record: R,
        mut read_turn: T,
    ) -> Vec<RawEvent>
    where
        D: FnMut() -> Result<BTreeMap<String, u32>, String>,
        R: FnMut(&str) -> SeatRegister,
        T: FnMut(&str, f64) -> (Option<String>, Option<String>),
    {
        let mut out = Vec::new();
        let periodic = now >= self.next_at;
        if periodic {
            self.next_at = now + self.every_s.max(1.0);
            match detect() {
                Ok(found) => {
                    self.why = None;
                    for (seat, pid) in &self.latched {
                        if found.get(seat) != Some(pid) {
                            out.push(RawEvent {
                                etype: "seat.unlatched".into(),
                                at: now,
                                key: format!("{seat}@{pid}/off"),
                                data: json!({"seat": seat, "pid": pid}),
                            });
                            self.seen.remove(seat);
                        }
                    }
                    for (seat, pid) in &found {
                        if self.latched.get(seat) != Some(pid) {
                            out.push(RawEvent {
                                etype: "seat.latched".into(),
                                at: now,
                                key: format!("{seat}@{pid}"),
                                data: json!({"seat": seat, "pid": pid}),
                            });
                        }
                    }
                    self.latched = found;
                }
                Err(e) => {
                    self.why = Some(format!("the latch read failed: {e}"));
                }
            }
        }
        for (seat, pid) in &self.latched {
            let rec = seat_record(seat);
            let mark = (rec.session.clone(), rec.session_pid, rec.turn_stamp.clone());
            let prior = self.seen.get(seat).cloned();
            let same_mark = prior.as_ref().is_some_and(|(m, _)| m == &mark);
            let prior_ended = prior
                .as_ref()
                .and_then(|(_, s)| s.as_deref())
                .is_some_and(|s| LATCH_ENDED.contains(&s));
            if same_mark && !(periodic && !prior_ended) {
                continue;
            }
            let (state, why) = match rec.session.as_deref() {
                Some(sess) => read_turn(sess, now),
                None => (
                    None,
                    Some("its register record names no session".to_string()),
                ),
            };
            let unchanged =
                same_mark && prior.as_ref().and_then(|(_, s)| s.as_ref()) == state.as_ref();
            self.seen.insert(seat.clone(), (mark.clone(), state.clone()));
            if unchanged {
                continue;
            }
            let stamp = mark.2.as_deref().unwrap_or("-");
            out.push(RawEvent {
                etype: "seat.turn".into(),
                at: now,
                key: format!("{seat}@{pid}/{stamp}"),
                data: json!({
                    "seat": seat,
                    "pid": pid,
                    "session": rec.session,
                    "live_pid": rec.session_pid,
                    "state": state,
                    "why": why,
                }),
            });
        }
        out
    }
}

// -- Pulse (fleetd/bones/pulse.py) ----------------------------------------------------------------------------------

pub fn pulse_age(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h", s / 3600)
    }
}

#[derive(Clone, Debug, Default)]
pub struct PulseInput {
    pub main_clause: Option<String>,
    pub live_clause: Option<String>,
    pub land_clause: Option<String>,
    pub routes_clause: Option<String>,
    pub open_obligations: usize,
    pub seat_obligations: usize,
    /// The BNW watch's clause (bnw.rs `Watch::phrase`): the marked rows past their window or missed unread, else None.
    pub bnw_clause: Option<String>,
    pub unearned_checks: usize,
    pub promises_clause: Option<String>,
    pub goal_clause: Option<String>,
    pub burn_mode_clause: Option<String>,
    pub score_evidence: Vec<String>,
    pub ranked_breaches: Vec<String>,
    pub lowest_broken_lead: Option<String>,
}

pub fn pulse_line(input: &PulseInput, seat: Option<&str>) -> String {
    let clauses = [&input.main_clause, &input.live_clause, &input.land_clause, &input.routes_clause];
    let mut parts: Vec<String> = clauses.into_iter().flatten().cloned().collect();
    let yours = seat.map(|_| format!(", {} yours", input.seat_obligations)).unwrap_or_default();
    parts.push(format!("obligations: {} open{yours}", input.open_obligations));
    // gen3 pulse.line: the bnw duty rides right behind the obligations it opens.
    parts.extend(input.bnw_clause.clone());
    if input.unearned_checks > 0 {
        parts.push(format!("unearned checks: {} open (fleet q heal)", input.unearned_checks));
    }
    parts.extend([&input.promises_clause, &input.goal_clause].into_iter().flatten().cloned());
    parts.extend(input.burn_mode_clause.as_ref().map(|b| format!("burn mode: {b}")));
    // The lead: the ranked breaches above target, then the lowest broken layer, then the score evidence.
    let above = (!input.ranked_breaches.is_empty()).then(|| format!("above target: {}", input.ranked_breaches.join("; ")));
    let evidence = (!input.score_evidence.is_empty()).then(|| format!("score evidence: {}", input.score_evidence.join("; ")));
    let lead = above.into_iter().chain(input.lowest_broken_lead.clone()).chain(evidence);
    lead.chain(parts).collect::<Vec<_>>().join(" · ")
}

/// A clause the pulse reads at its query instant (epoch seconds): None while its number is level or zero.
pub type Clause = Arc<dyn Fn(f64) -> Option<String> + Send + Sync>;

/// How often the `pulse` projection refreshes `<state_root>/.state/pulse.json` for prompt-time `[fleet state]`.
const PULSE_PUBLISH_INTERVAL: Duration = Duration::from_secs(30);

/// `fleet q pulse [--seat S]` (gen3 pulse.mount): a view with no fold of its own, read at the query over the kernel's open
/// obligations and the clauses the front mounted. A clause whose projection gen5 has not built is absent, as gen3's line
/// omits a projection its kernel does not hold. Also publishes `<state_root>/.state/pulse.json` on start and on its
/// cadence when the rendered line changes so `fleetd-hooks::prompt_lanes::state_lane` renders live bones state.
struct Pulse {
    kernel: Arc<Kernel>,
    bnw: Option<Clause>,
    pulse_path: PathBuf,
    last_line: Option<String>,
}

impl Pulse {
    fn render(&self, seat: Option<&str>) -> String {
        // Each clause is read before the obligations: the bnw watch takes its own lock and then the kernel's.
        let bnw_clause = self.bnw.as_ref().and_then(|said| said(secs(now_system_time())));
        let held = hold(&self.kernel.held);
        let open: Vec<_> = held.values().filter(|h| h.state == State::Open).collect();
        let seat_obligations = seat.map_or(0, |s| open.iter().filter(|h| h.owner == s).count());
        let input = PulseInput { open_obligations: open.len(), seat_obligations, bnw_clause, ..PulseInput::default() };
        pulse_line(&input, seat)
    }
}

impl Body for Pulse {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(PULSE_PUBLISH_INTERVAL);
        let line = self.render(None);
        if self.last_line.as_deref() == Some(line.as_str()) && self.pulse_path.is_file() {
            return Outcome::Unchanged;
        }
        if let Some(parent) = self.pulse_path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                return Outcome::Failed(format!("pulse dir: {err}"));
            }
        }
        let doc = json!({
            "line": &line,
            "updated_at": secs(ctx.now),
        });
        match crate::health_passes::atomic_write_json(&self.pulse_path, &doc, 0o644) {
            Ok(()) => {
                self.last_line = Some(line);
                Outcome::Changed
            }
            Err(err) => Outcome::Failed(format!("pulse write: {err}")),
        }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let seat = args.iter().position(|a| a == "--seat").and_then(|i| args.get(i + 1)).map(String::as_str);
        Some(vec![self.render(seat)])
    }
}

/// Mount `fleet q pulse` on `bones` over the clauses given, and publish `<state_root>/.state/pulse.json`.
pub fn mount_pulse(bones: &Bones, bnw: Option<Clause>) -> Result<(), String> {
    let pulse_path = bones.state_root().join(".state").join("pulse.json");
    let body = Box::new(Pulse {
        kernel: Arc::clone(&bones.kernel),
        bnw,
        pulse_path,
        last_line: None,
    });
    let doc = "one state line for the prompt inject [--seat S]".to_string();
    bones.project(
        "pulse",
        5,
        Mount { inputs: Vec::new(), due_in: Some(PULSE_PUBLISH_INTERVAL), at_start: true, doc, body },
    )
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn file_tail_refuses_symlink_target() {
        let dir = std::env::temp_dir().join(format!("g5-loops-tail-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.jsonl");
        let link = dir.join("link.jsonl");
        std::fs::write(&real, "line-one\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut tail = FileTail::new("sym-tail", &link);
        let slice = tail.poll_bounded(100.0, 4096, |line, at| {
            DecodeAction::Events(vec![RawEvent {
                etype: "hook.tail".into(),
                at,
                key: line.to_string(),
                data: json!({}),
            }])
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(tail.read_state, ReadState::Unreadable, "FileTail must refuse symlink");
        assert!(slice.events.is_empty(), "FileTail must emit no events from symlink target");
    }
}
